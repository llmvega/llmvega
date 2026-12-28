//! What a FOCUS cost file is made of: one row per day for each combination of key, team, project,
//! organization, model group, deployment, provider and call type, from the daily rollups.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::{Result, Store, Visibility};

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct FocusRow {
    pub day: NaiveDate,
    pub api_key_id: Option<Uuid>,
    pub key_name: Option<String>,
    pub team_id: Option<Uuid>,
    pub team_name: Option<String>,
    pub project_id: Option<Uuid>,
    pub project_name: Option<String>,
    pub organization_id: Option<Uuid>,
    pub organization_name: Option<String>,
    pub model_group: String,
    pub deployment_id: String,
    pub provider: String,
    pub call_type: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub spend: Decimal,
    pub requests: i64,
}

impl Store {
    /// The rows from `from` to `to`, both included, that `vis` may see: at most `limit`, and whether
    /// there were more. Someone who sees only their own requests gets the rows recorded for them.
    pub async fn focus_rows(
        &self,
        vis: &Visibility,
        from: NaiveDate,
        to: NaiveDate,
        limit: usize,
    ) -> Result<(Vec<FocusRow>, bool)> {
        let only_own = !vis.all && vis.org_ids.is_empty() && vis.team_ids.is_empty() && vis.project_ids.is_empty();
        let dimension = if only_own { "user" } else { "global" };
        let none = |column: &str| format!("NULLIF(u.{column}, '00000000-0000-0000-0000-000000000000'::uuid)");
        let query = format!(
            "SELECT u.day, {key} AS api_key_id, k.name AS key_name, {team} AS team_id, t.name AS team_name, \
                 {project} AS project_id, p.name AS project_name, {org} AS organization_id, o.name AS organization_name, \
                 u.model_group, u.deployment_id, u.provider, u.call_type, u.prompt_tokens, u.completion_tokens, \
                 u.cache_read_tokens, u.cache_write_tokens, u.reasoning_tokens, u.spend, u.requests \
             FROM usage_daily u \
             LEFT JOIN api_keys k ON k.id = u.api_key_id \
             LEFT JOIN teams t ON t.id = u.team_id \
             LEFT JOIN projects p ON p.id = u.project_id \
             LEFT JOIN organizations o ON o.id = u.organization_id \
             WHERE u.dimension_type = $1 AND u.day >= $2 AND u.day <= $3 \
               AND ($4 OR u.organization_id = ANY($5) OR u.team_id = ANY($6) OR u.project_id = ANY($7) \
                    OR (u.dimension_type = 'user' AND u.dimension_id = $8)) \
             ORDER BY u.day, u.organization_id, u.team_id, u.project_id, u.api_key_id, u.model_group, u.deployment_id, \
                 u.provider, u.call_type \
             LIMIT $9",
            key = none("api_key_id"),
            team = none("team_id"),
            project = none("project_id"),
            org = none("organization_id"),
        );
        let mut tx = self.begin().await?;
        let mut rows: Vec<FocusRow> = sqlx::query_as(&query)
            .bind(dimension)
            .bind(from)
            .bind(to)
            .bind(vis.all)
            .bind(&vis.org_ids)
            .bind(&vis.team_ids)
            .bind(&vis.project_ids)
            .bind(vis.user_id.map(|u| u.to_string()))
            .bind((limit + 1) as i64)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        let more = rows.len() > limit;
        rows.truncate(limit);
        Ok((rows, more))
    }
}
