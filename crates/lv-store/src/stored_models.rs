//! Models and named credentials added at run time. Secrets arrive
//! already encrypted by the caller and never leave in the clear; what is returned and audited
//! says only which credentials there are.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use uuid::Uuid;

use crate::{Actor, Page, Paged, Result, Store, StoreError, paged, snapshot};

/// A named provider credential, without its secrets.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct Credential {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    /// The provider it is meant for, if any.
    pub provider: Option<String>,
    pub has_api_key: bool,
    /// The names of the credentials it holds, such as `aws_access_key_id`; never their values.
    pub credential_names: Vec<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewCredential {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub provider: Option<String>,
    pub secrets: Vec<u8>,
    pub has_api_key: bool,
    pub credential_names: Vec<String>,
}

/// `None` leaves a field as it is. `description` and `provider` are cleared with `Some(None)`.
#[derive(Debug, Clone, Default)]
pub struct CredentialPatch {
    pub name: Option<String>,
    pub description: Option<Option<String>>,
    pub provider: Option<Option<String>>,
    pub secrets: Option<(Vec<u8>, bool, Vec<String>)>,
}

/// A deployment added at run time, without its secrets.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct StoredModel {
    pub id: Uuid,
    pub model_group: String,
    pub provider: String,
    pub model: String,
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub region: Option<String>,
    /// The named credential it uses, if it uses one.
    pub credential_id: Option<Uuid>,
    /// Whether it has credentials of its own (when it uses no named credential).
    pub has_own_secrets: bool,
    pub has_api_key: bool,
    pub credential_names: Vec<String>,
    pub weight: i32,
    pub order_index: i32,
    pub rpm: Option<i64>,
    pub tpm: Option<i64>,
    pub max_parallel: Option<i32>,
    pub timeout_ms: Option<i64>,
    pub stream_timeout_ms: Option<i64>,
    pub max_input_tokens: Option<i64>,
    pub mode: String,
    pub tags: Vec<String>,
    /// A blocked model takes no requests, and its group routes around it.
    pub blocked: bool,
    /// The catalog model it is priced as, where `model` is a name of its own.
    pub base_model: Option<String>,
    /// Its own prices, such as `input_cost_per_token`, as decimal strings, in place of the catalog's.
    #[sqlx(json)]
    pub prices: BTreeMap<String, String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Where a stored model's secrets come from.
#[derive(Debug, Clone)]
pub enum ModelSecrets {
    /// None: the provider needs none.
    None,
    /// Its own, encrypted under the model's id.
    Own { sealed: Vec<u8>, has_api_key: bool, credential_names: Vec<String> },
    /// A named credential's.
    Credential(Uuid),
}

#[derive(Debug, Clone)]
pub struct NewStoredModel {
    pub id: Uuid,
    pub model_group: String,
    pub provider: String,
    pub model: String,
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub region: Option<String>,
    pub secrets: ModelSecrets,
    pub weight: i32,
    pub order_index: i32,
    pub rpm: Option<i64>,
    pub tpm: Option<i64>,
    pub max_parallel: Option<i32>,
    pub timeout_ms: Option<i64>,
    pub stream_timeout_ms: Option<i64>,
    pub max_input_tokens: Option<i64>,
    pub mode: String,
    pub tags: Vec<String>,
    pub blocked: bool,
    pub base_model: Option<String>,
    pub prices: BTreeMap<String, String>,
}

/// `None` leaves a field as it is. Fields that can be cleared take `Some(None)`.
#[derive(Debug, Clone, Default)]
pub struct StoredModelPatch {
    pub model_group: Option<String>,
    pub model: Option<String>,
    pub api_base: Option<Option<String>>,
    pub api_version: Option<Option<String>>,
    pub region: Option<Option<String>>,
    pub secrets: Option<ModelSecrets>,
    pub weight: Option<i32>,
    pub order_index: Option<i32>,
    pub rpm: Option<Option<i64>>,
    pub tpm: Option<Option<i64>>,
    pub max_parallel: Option<Option<i32>>,
    pub timeout_ms: Option<Option<i64>>,
    pub stream_timeout_ms: Option<Option<i64>>,
    pub max_input_tokens: Option<Option<i64>>,
    pub mode: Option<String>,
    pub tags: Option<Vec<String>>,
    pub blocked: Option<bool>,
    pub base_model: Option<Option<String>>,
    pub prices: Option<BTreeMap<String, String>>,
}

/// A stored model with its encrypted secrets, for routing: its own, or its credential's.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct RoutableModel {
    #[sqlx(flatten)]
    pub model: StoredModel,
    /// Its own secrets, sealed under the model's id.
    pub own_secrets: Option<Vec<u8>>,
    /// Its named credential's secrets, sealed under the credential's id.
    pub credential_secrets: Option<Vec<u8>>,
}

const CREDENTIAL_COLUMNS: &str =
    "id, name, description, provider, has_api_key, credential_names, created_by, created_at, updated_at";

const MODEL_COLUMNS: &str = "id, model_group, provider, model, api_base, api_version, region, credential_id, \
     secrets IS NOT NULL AS has_own_secrets, has_api_key, credential_names, weight, order_index, rpm, tpm, max_parallel, \
     timeout_ms, stream_timeout_ms, max_input_tokens, mode, tags, blocked, base_model, prices, created_by, created_at, updated_at";

/// The stored columns for a model's secrets: (sealed, has_api_key, credential_names, credential_id).
fn secret_columns(s: &ModelSecrets) -> (Option<&[u8]>, bool, Vec<String>, Option<Uuid>) {
    match s {
        ModelSecrets::None => (None, false, vec![], None),
        ModelSecrets::Own { sealed, has_api_key, credential_names } => {
            (Some(sealed.as_slice()), *has_api_key, credential_names.clone(), None)
        }
        ModelSecrets::Credential(id) => (None, false, vec![], Some(*id)),
    }
}

impl Store {
    // -----------------------------------------------------------------------------------------
    // Named credentials
    // -----------------------------------------------------------------------------------------

    pub async fn create_credential(&self, actor: &Actor, c: NewCredential) -> Result<Credential> {
        let mut tx = self.begin().await?;
        let out: Credential = sqlx::query_as(&format!(
            "INSERT INTO credentials (id, name, description, provider, secrets, has_api_key, credential_names, created_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING {CREDENTIAL_COLUMNS}"
        ))
        .bind(c.id)
        .bind(&c.name)
        .bind(&c.description)
        .bind(&c.provider)
        .bind(&c.secrets)
        .bind(c.has_api_key)
        .bind(&c.credential_names)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "credentials.create",
            ("credential", out.id.to_string()),
            (None, None),
            None,
            Some(snapshot(&out)),
        )
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn get_credential(&self, id: Uuid) -> Result<Credential> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(&format!("SELECT {CREDENTIAL_COLUMNS} FROM credentials WHERE id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn credential_by_name(&self, name: &str) -> Result<Credential> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(&format!("SELECT {CREDENTIAL_COLUMNS} FROM credentials WHERE name = $1"))
            .bind(name)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_credentials(&self, page: Page) -> Result<Paged<Credential>> {
        let mut tx = self.begin().await?;
        let rows: Vec<Credential> = sqlx::query_as(&format!(
            "SELECT {CREDENTIAL_COLUMNS} FROM credentials WHERE ($1::uuid IS NULL OR id > $1) ORDER BY id LIMIT $2"
        ))
        .bind(page.after)
        .bind(page.limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |c| c.id))
    }

    /// A credential's encrypted secrets, to test a model with before saving it.
    pub async fn credential_secrets(&self, id: Uuid) -> Result<Vec<u8>> {
        let mut tx = self.begin().await?;
        let out =
            sqlx::query_scalar("SELECT secrets FROM credentials WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    /// How many stored models use each credential that any uses.
    pub async fn credential_use_counts(&self) -> Result<std::collections::HashMap<Uuid, i64>> {
        let mut tx = self.begin().await?;
        let rows: Vec<(Uuid, i64)> = sqlx::query_as(
            "SELECT credential_id, count(*) FROM stored_models WHERE credential_id IS NOT NULL GROUP BY credential_id",
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows.into_iter().collect())
    }

    /// How many stored models use a credential.
    pub async fn credential_uses(&self, id: Uuid) -> Result<i64> {
        let mut tx = self.begin().await?;
        let n = sqlx::query_scalar("SELECT count(*) FROM stored_models WHERE credential_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(n)
    }

    pub async fn update_credential(&self, actor: &Actor, id: Uuid, p: CredentialPatch) -> Result<Credential> {
        let mut tx = self.begin().await?;
        let before: Credential =
            sqlx::query_as(&format!("SELECT {CREDENTIAL_COLUMNS} FROM credentials WHERE id = $1 FOR UPDATE"))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        actor.check_version(before.updated_at)?;
        let (secrets, has_key, names) = match p.secrets {
            Some((s, k, n)) => (Some(s), Some(k), Some(n)),
            None => (None, None, None),
        };
        let after: Credential = sqlx::query_as(&format!(
            "UPDATE credentials SET name = coalesce($2, name), \
             description = CASE WHEN $3 THEN $4 ELSE description END, \
             provider = CASE WHEN $5 THEN $6 ELSE provider END, \
             secrets = coalesce($7, secrets), has_api_key = coalesce($8, has_api_key), \
             credential_names = coalesce($9, credential_names), updated_at = now() \
             WHERE id = $1 RETURNING {CREDENTIAL_COLUMNS}"
        ))
        .bind(id)
        .bind(p.name)
        .bind(p.description.is_some())
        .bind(p.description.flatten())
        .bind(p.provider.is_some())
        .bind(p.provider.flatten())
        .bind(secrets)
        .bind(has_key)
        .bind(names)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "credentials.update",
            ("credential", id.to_string()),
            (None, None),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    /// Deletes a credential no model uses.
    pub async fn delete_credential(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: Credential =
            sqlx::query_as(&format!("SELECT {CREDENTIAL_COLUMNS} FROM credentials WHERE id = $1 FOR UPDATE"))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        actor.check_version(before.updated_at)?;
        let uses: i64 = sqlx::query_scalar("SELECT count(*) FROM stored_models WHERE credential_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        if uses > 0 {
            return Err(StoreError::Conflict(format!(
                "{uses} model{} still use{} this credential",
                if uses == 1 { "" } else { "s" },
                if uses == 1 { "s" } else { "" }
            )));
        }
        sqlx::query("DELETE FROM credentials WHERE id = $1").bind(id).execute(&mut *tx).await?;
        Self::audit(
            &mut tx,
            actor,
            "credentials.delete",
            ("credential", id.to_string()),
            (None, None),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Models added at run time
    // -----------------------------------------------------------------------------------------

    pub async fn create_stored_model(&self, actor: &Actor, m: NewStoredModel) -> Result<StoredModel> {
        let mut tx = self.begin().await?;
        let (sealed, has_key, names, credential) = secret_columns(&m.secrets);
        let out: StoredModel = sqlx::query_as(&format!(
            "INSERT INTO stored_models (id, model_group, provider, model, api_base, api_version, region, credential_id, secrets, \
             has_api_key, credential_names, weight, order_index, rpm, tpm, max_parallel, timeout_ms, stream_timeout_ms, \
             max_input_tokens, mode, tags, blocked, created_by, base_model, prices) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25) \
             RETURNING {MODEL_COLUMNS}"
        ))
        .bind(m.id)
        .bind(&m.model_group)
        .bind(&m.provider)
        .bind(&m.model)
        .bind(&m.api_base)
        .bind(&m.api_version)
        .bind(&m.region)
        .bind(credential)
        .bind(sealed)
        .bind(has_key)
        .bind(&names)
        .bind(m.weight)
        .bind(m.order_index)
        .bind(m.rpm)
        .bind(m.tpm)
        .bind(m.max_parallel)
        .bind(m.timeout_ms)
        .bind(m.stream_timeout_ms)
        .bind(m.max_input_tokens)
        .bind(&m.mode)
        .bind(&m.tags)
        .bind(m.blocked)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .bind(&m.base_model)
        .bind(sqlx::types::Json(&m.prices))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "models.create",
            ("model", out.id.to_string()),
            (None, None),
            None,
            Some(snapshot(&out)),
        )
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn get_stored_model(&self, id: Uuid) -> Result<StoredModel> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(&format!("SELECT {MODEL_COLUMNS} FROM stored_models WHERE id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_stored_models(&self, page: Page) -> Result<Paged<StoredModel>> {
        let mut tx = self.begin().await?;
        let rows: Vec<StoredModel> = sqlx::query_as(&format!(
            "SELECT {MODEL_COLUMNS} FROM stored_models WHERE ($1::uuid IS NULL OR id > $1) ORDER BY id LIMIT $2"
        ))
        .bind(page.after)
        .bind(page.limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |m| m.id))
    }

    pub async fn update_stored_model(&self, actor: &Actor, id: Uuid, p: StoredModelPatch) -> Result<StoredModel> {
        let mut tx = self.begin().await?;
        let before: StoredModel =
            sqlx::query_as(&format!("SELECT {MODEL_COLUMNS} FROM stored_models WHERE id = $1 FOR UPDATE"))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        actor.check_version(before.updated_at)?;
        let replace_secrets = p.secrets.is_some();
        let secrets = p.secrets.unwrap_or(ModelSecrets::None);
        let (sealed, has_key, names, credential) = secret_columns(&secrets);
        // `CASE WHEN set THEN value ELSE column END` for each field that can also be cleared.
        let after: StoredModel = sqlx::query_as(&format!(
            "UPDATE stored_models SET model_group = coalesce($2, model_group), model = coalesce($3, model), \
             api_base = CASE WHEN $4 THEN $5 ELSE api_base END, \
             api_version = CASE WHEN $6 THEN $7 ELSE api_version END, \
             region = CASE WHEN $8 THEN $9 ELSE region END, \
             credential_id = CASE WHEN $10 THEN $11 ELSE credential_id END, \
             secrets = CASE WHEN $10 THEN $12 ELSE secrets END, \
             has_api_key = CASE WHEN $10 THEN $13 ELSE has_api_key END, \
             credential_names = CASE WHEN $10 THEN $14 ELSE credential_names END, \
             weight = coalesce($15, weight), order_index = coalesce($16, order_index), \
             rpm = CASE WHEN $17 THEN $18 ELSE rpm END, tpm = CASE WHEN $19 THEN $20 ELSE tpm END, \
             max_parallel = CASE WHEN $21 THEN $22 ELSE max_parallel END, \
             timeout_ms = CASE WHEN $23 THEN $24 ELSE timeout_ms END, \
             stream_timeout_ms = CASE WHEN $25 THEN $26 ELSE stream_timeout_ms END, \
             max_input_tokens = CASE WHEN $27 THEN $28 ELSE max_input_tokens END, \
             mode = coalesce($29, mode), tags = coalesce($30, tags), blocked = coalesce($31, blocked), \
             base_model = CASE WHEN $32 THEN $33 ELSE base_model END, prices = coalesce($34, prices), updated_at = now() \
             WHERE id = $1 RETURNING {MODEL_COLUMNS}"
        ))
        .bind(id)
        .bind(p.model_group)
        .bind(p.model)
        .bind(p.api_base.is_some())
        .bind(p.api_base.flatten())
        .bind(p.api_version.is_some())
        .bind(p.api_version.flatten())
        .bind(p.region.is_some())
        .bind(p.region.flatten())
        .bind(replace_secrets)
        .bind(credential)
        .bind(sealed)
        .bind(has_key)
        .bind(&names)
        .bind(p.weight)
        .bind(p.order_index)
        .bind(p.rpm.is_some())
        .bind(p.rpm.flatten())
        .bind(p.tpm.is_some())
        .bind(p.tpm.flatten())
        .bind(p.max_parallel.is_some())
        .bind(p.max_parallel.flatten())
        .bind(p.timeout_ms.is_some())
        .bind(p.timeout_ms.flatten())
        .bind(p.stream_timeout_ms.is_some())
        .bind(p.stream_timeout_ms.flatten())
        .bind(p.max_input_tokens.is_some())
        .bind(p.max_input_tokens.flatten())
        .bind(p.mode)
        .bind(p.tags)
        .bind(p.blocked)
        .bind(p.base_model.is_some())
        .bind(p.base_model.flatten())
        .bind(p.prices.map(sqlx::types::Json))
        .fetch_one(&mut *tx)
        .await?;
        let action = match (before.blocked, after.blocked) {
            (false, true) => "models.block",
            (true, false) => "models.unblock",
            _ => "models.update",
        };
        Self::audit(
            &mut tx,
            actor,
            action,
            ("model", id.to_string()),
            (None, None),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn delete_stored_model(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: StoredModel =
            sqlx::query_as(&format!("DELETE FROM stored_models WHERE id = $1 RETURNING {MODEL_COLUMNS}"))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        actor.check_version(before.updated_at)?;
        Self::audit(
            &mut tx,
            actor,
            "models.delete",
            ("model", id.to_string()),
            (None, None),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Every stored model with the encrypted secrets it routes with, for loading into the router.
    pub async fn all_stored_models(&self) -> Result<Vec<RoutableModel>> {
        let mut tx = self.begin().await?;
        let columns = MODEL_COLUMNS
            .split(", ")
            .map(|c| if c.contains(" AS ") { format!("m.{c}") } else { format!("m.{}", c.trim()) })
            .collect::<Vec<_>>()
            .join(", ");
        let out = sqlx::query_as(&format!(
            "SELECT {columns}, m.secrets AS own_secrets, c.secrets AS credential_secrets \
             FROM stored_models m LEFT JOIN credentials c ON c.id = m.credential_id ORDER BY m.id"
        ))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }
}
