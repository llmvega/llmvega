//! MCP servers added while running, and object permissions: who may use an MCP server (and which
//! of its tools), a vector store or a search tool.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{Actor, Result, Store, StoreError};

/// An MCP server added through the API. What is sent to it is sealed and never shown.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct McpServer {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub url: String,
    /// `null` for a shared server.
    pub organization_id: Option<Uuid>,
    #[serde(skip)]
    #[schemars(skip)]
    pub sealed: Option<Vec<u8>>,
    /// The headers sent with every request, by name; their values are not shown.
    pub header_names: Vec<String>,
    /// The only tools offered from it; empty offers all it lists.
    pub allowed_tools: Vec<String>,
    /// Whether every caller (within its organization, for an organization's) may use it ungranted.
    pub available_to_all: bool,
    pub enabled: bool,
    pub timeout_ms: i32,
    /// What a call of any of its tools costs, in dollars.
    #[schemars(with = "Option<String>")]
    pub cost_per_call: Option<rust_decimal::Decimal>,
    /// What a call of a particular tool costs, in place of `cost_per_call`.
    #[schemars(with = "std::collections::BTreeMap<String, String>")]
    pub tool_costs: sqlx::types::Json<std::collections::BTreeMap<String, rust_decimal::Decimal>>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

/// What a caller asks to store; `sealed` holds the headers.
#[derive(Debug, Clone)]
pub struct McpServerValues {
    /// Used for a new server, whose sealed headers are bound to it; ignored on a replacement.
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub url: String,
    pub organization_id: Option<Uuid>,
    pub sealed: Option<Vec<u8>>,
    pub header_names: Vec<String>,
    pub allowed_tools: Vec<String>,
    pub available_to_all: bool,
    pub enabled: bool,
    pub timeout_ms: i32,
    pub cost_per_call: Option<rust_decimal::Decimal>,
    pub tool_costs: std::collections::BTreeMap<String, rust_decimal::Decimal>,
}

/// A grant of something to a key, a user, a team, a project or an organization.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct ObjectPermission {
    pub id: Uuid,
    /// `key`, `user`, `team`, `project` or `organization`.
    pub subject_type: String,
    pub subject_id: Uuid,
    /// `mcp_server`, `vector_store` or `search_tool`.
    pub object_type: String,
    /// The object's name.
    pub object_id: String,
    /// For an MCP server: the only tools granted; empty grants all it offers.
    pub tools: Vec<String>,
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewObjectPermission {
    pub subject_type: String,
    pub subject_id: Uuid,
    pub object_type: String,
    pub object_id: String,
    pub tools: Vec<String>,
    /// Where the subject is, so its administrators see the grant.
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
}

/// Whom a request acts for, from the key up: what grants to any of them reach.
#[derive(Debug, Clone, Default)]
pub struct Subjects {
    pub key: Option<Uuid>,
    pub user: Option<Uuid>,
    pub team: Option<Uuid>,
    pub project: Option<Uuid>,
    pub organization: Option<Uuid>,
}

fn snapshot(s: &McpServer) -> Value {
    json!({
        "id": s.id, "name": s.name, "description": s.description, "url": s.url,
        "organization_id": s.organization_id, "header_names": s.header_names,
        "allowed_tools": s.allowed_tools, "available_to_all": s.available_to_all,
        "enabled": s.enabled, "timeout_ms": s.timeout_ms,
        "cost_per_call": s.cost_per_call, "tool_costs": s.tool_costs.0,
    })
}

fn server_conflict(e: sqlx::Error) -> StoreError {
    match &e {
        sqlx::Error::Database(db) if db.code().as_deref() == Some("23505") => {
            StoreError::Conflict("an MCP server already has that name".into())
        }
        _ => StoreError::from(e),
    }
}

impl Store {
    pub async fn create_mcp_server(&self, actor: &Actor, v: &McpServerValues) -> Result<McpServer> {
        let mut tx = self.begin().await?;
        let by = format!("{}:{}", actor.kind, actor.id);
        let row: McpServer = sqlx::query_as(
            "INSERT INTO mcp_servers (id, name, description, url, organization_id, sealed, header_names, allowed_tools, \
             available_to_all, enabled, timeout_ms, cost_per_call, tool_costs, created_by, updated_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $14) RETURNING *",
        )
        .bind(v.id)
        .bind(&v.name)
        .bind(&v.description)
        .bind(&v.url)
        .bind(v.organization_id)
        .bind(v.sealed.as_ref().filter(|s| !s.is_empty()))
        .bind(&v.header_names)
        .bind(&v.allowed_tools)
        .bind(v.available_to_all)
        .bind(v.enabled)
        .bind(v.timeout_ms)
        .bind(v.cost_per_call)
        .bind(sqlx::types::Json(&v.tool_costs))
        .bind(&by)
        .fetch_one(&mut *tx)
        .await
        .map_err(server_conflict)?;
        Self::audit(
            &mut tx,
            actor,
            "mcp_servers.create",
            ("mcp_server", row.id.to_string()),
            (row.organization_id, None),
            None,
            Some(snapshot(&row)),
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn get_mcp_server(&self, id: Uuid) -> Result<McpServer> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as("SELECT * FROM mcp_servers WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(row)
    }

    /// The servers the caller can see, by name.
    pub async fn list_mcp_servers(&self) -> Result<Vec<McpServer>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as("SELECT * FROM mcp_servers ORDER BY name").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Replaces a server's settings. `sealed` of `None` keeps what is sent to it; an empty one
    /// removes it.
    pub async fn replace_mcp_server(&self, actor: &Actor, id: Uuid, v: &McpServerValues) -> Result<McpServer> {
        let mut tx = self.begin().await?;
        let before: McpServer =
            sqlx::query_as("SELECT * FROM mcp_servers WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let (sealed, header_names) = match &v.sealed {
            Some(s) if s.is_empty() => (None, vec![]),
            Some(s) => (Some(s.clone()), v.header_names.clone()),
            None => (before.sealed.clone(), before.header_names.clone()),
        };
        let row: McpServer = sqlx::query_as(
            "UPDATE mcp_servers SET name = $2, description = $3, url = $4, sealed = $5, header_names = $6, \
             allowed_tools = $7, available_to_all = $8, enabled = $9, timeout_ms = $10, cost_per_call = $11, \
             tool_costs = $12, updated_by = $13, updated_at = now() \
             WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(&v.name)
        .bind(&v.description)
        .bind(&v.url)
        .bind(&sealed)
        .bind(&header_names)
        .bind(&v.allowed_tools)
        .bind(v.available_to_all)
        .bind(v.enabled)
        .bind(v.timeout_ms)
        .bind(v.cost_per_call)
        .bind(sqlx::types::Json(&v.tool_costs))
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await
        .map_err(server_conflict)?;
        // Grants and access groups name the server; they follow it when it is renamed.
        if before.name != row.name {
            sqlx::query(
                "UPDATE object_permissions SET object_id = $2 WHERE object_type = 'mcp_server' AND object_id = $1",
            )
            .bind(&before.name)
            .bind(&row.name)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE access_groups SET mcp_servers = array_replace(mcp_servers, $1, $2) WHERE $1 = ANY (mcp_servers)",
            )
            .bind(&before.name)
            .bind(&row.name)
            .execute(&mut *tx)
            .await?;
        }
        Self::audit(
            &mut tx,
            actor,
            "mcp_servers.update",
            ("mcp_server", row.id.to_string()),
            (row.organization_id, None),
            Some(snapshot(&before)),
            Some(snapshot(&row)),
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Deletes a server, every grant of it, and its place in access groups.
    pub async fn delete_mcp_server(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let row: McpServer =
            sqlx::query_as("DELETE FROM mcp_servers WHERE id = $1 RETURNING *").bind(id).fetch_one(&mut *tx).await?;
        sqlx::query("DELETE FROM object_permissions WHERE object_type = 'mcp_server' AND object_id = $1")
            .bind(&row.name)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE access_groups SET mcp_servers = array_remove(mcp_servers, $1) WHERE $1 = ANY (mcp_servers)",
        )
        .bind(&row.name)
        .execute(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "mcp_servers.delete",
            ("mcp_server", row.id.to_string()),
            (row.organization_id, None),
            Some(snapshot(&row)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Every enabled server, for the data plane (an unscoped store).
    pub async fn enabled_mcp_servers(&self) -> Result<Vec<McpServer>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as("SELECT * FROM mcp_servers WHERE enabled ORDER BY name").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn create_object_permission(&self, actor: &Actor, p: &NewObjectPermission) -> Result<ObjectPermission> {
        let mut tx = self.begin().await?;
        let row: ObjectPermission = sqlx::query_as(
            "INSERT INTO object_permissions (id, subject_type, subject_id, object_type, object_id, tools, organization_id, team_id, created_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(&p.subject_type)
        .bind(p.subject_id)
        .bind(&p.object_type)
        .bind(&p.object_id)
        .bind(&p.tools)
        .bind(p.organization_id)
        .bind(p.team_id)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(db) if db.code().as_deref() == Some("23505") => {
                StoreError::Conflict("that is already granted; delete the grant to change it".into())
            }
            _ => StoreError::from(e),
        })?;
        Self::audit(
            &mut tx,
            actor,
            "object_permissions.create",
            ("object_permission", row.id.to_string()),
            (row.organization_id, row.team_id),
            None,
            Some(json!(row)),
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn get_object_permission(&self, id: Uuid) -> Result<ObjectPermission> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as("SELECT * FROM object_permissions WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Grants the caller can see, of one kind of object and, if named, one object or subject.
    pub async fn list_object_permissions(
        &self,
        object_type: Option<&str>,
        object_id: Option<&str>,
        subject: Option<(&str, Uuid)>,
    ) -> Result<Vec<ObjectPermission>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as(
            "SELECT * FROM object_permissions WHERE ($1::text IS NULL OR object_type = $1) \
             AND ($2::text IS NULL OR object_id = $2) AND ($3::text IS NULL OR (subject_type = $3 AND subject_id = $4)) \
             ORDER BY object_type, object_id, created_at LIMIT 1000",
        )
        .bind(object_type)
        .bind(object_id)
        .bind(subject.map(|s| s.0))
        .bind(subject.map(|s| s.1))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn delete_object_permission(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let row: ObjectPermission = sqlx::query_as("DELETE FROM object_permissions WHERE id = $1 RETURNING *")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "object_permissions.delete",
            ("object_permission", row.id.to_string()),
            (row.organization_id, row.team_id),
            Some(json!(row)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The grants of one kind of object that reach a request, as (object, tools) pairs. A grant of
    /// an access group (`group:<id>`) reaches each MCP server in it, every tool.
    pub async fn grants_reaching(&self, object_type: &str, who: &Subjects) -> Result<Vec<(String, Vec<String>)>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as(
            "WITH g AS (SELECT object_id, tools FROM object_permissions WHERE object_type = $1 AND ( \
               (subject_type = 'key' AND subject_id = $2) OR (subject_type = 'user' AND subject_id = $3) \
               OR (subject_type = 'team' AND subject_id = $4) OR (subject_type = 'project' AND subject_id = $5) \
               OR (subject_type = 'organization' AND subject_id = $6))) \
             SELECT object_id, tools FROM g WHERE object_id NOT LIKE 'group:%' \
             UNION ALL \
             SELECT unnest(a.mcp_servers), '{}'::text[] FROM g JOIN access_groups a ON g.object_id = 'group:' || a.id::text \
             WHERE $1 = 'mcp_server'",
        )
        .bind(object_type)
        .bind(who.key)
        .bind(who.user)
        .bind(who.team)
        .bind(who.project)
        .bind(who.organization)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }
}
