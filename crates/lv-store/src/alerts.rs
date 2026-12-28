//! Alert rules added through the management API, what each rule has been told, a history of
//! what was sent, and once-a-day work claimed by one instance.

use chrono::{DateTime, NaiveDate, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::json;
use uuid::Uuid;

use crate::{Actor, Page, Paged, Result, Store, StoreError, paged};

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema, sqlx::FromRow)]
pub struct AlertRule {
    pub id: Uuid,
    pub name: String,
    pub enabled: bool,
    pub emails: Vec<String>,
    /// Empty means every kind.
    pub kinds: Vec<String>,
    pub repeat_after_mins: i32,
    /// Where it posts, sealed by the gateway; shown through it, without the addresses.
    #[serde(skip)]
    #[schemars(skip)]
    pub webhooks: Option<Vec<u8>>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewAlertRule {
    pub name: String,
    pub enabled: bool,
    pub emails: Vec<String>,
    pub kinds: Vec<String>,
    pub repeat_after_mins: i32,
    /// Sealed; `None` for none.
    pub webhooks: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema, sqlx::FromRow)]
pub struct AlertNotification {
    pub id: Uuid,
    /// The rule it was sent for: a stored rule's id, or `file-<name>` for one in the configuration.
    pub rule: String,
    pub kind: String,
    /// What it was about, such as a deployment's id.
    pub fingerprint: String,
    /// Whether it said that something is over.
    pub resolved: bool,
    pub subject: String,
    pub body: String,
    pub recipients: i32,
    /// `sent` or `failed`.
    pub status: String,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewAlertNotification {
    pub rule: String,
    pub kind: String,
    pub fingerprint: String,
    pub resolved: bool,
    pub subject: String,
    pub body: String,
    pub recipients: i32,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct GroupHealth {
    pub model_group: String,
    pub requests: i64,
    pub failures: i64,
    pub slow: i64,
}

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct Spender {
    pub name: String,
    pub spend: rust_decimal::Decimal,
    pub requests: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DayReport {
    pub day: NaiveDate,
    pub requests: i64,
    pub failures: i64,
    pub spend: rust_decimal::Decimal,
    pub tokens: i64,
    pub models: Vec<Spender>,
    pub teams: Vec<Spender>,
    pub keys: Vec<Spender>,
}

fn snapshot(rule: &AlertRule) -> serde_json::Value {
    json!({
        "id": rule.id, "name": rule.name, "enabled": rule.enabled, "emails": rule.emails,
        "kinds": rule.kinds, "repeat_after_mins": rule.repeat_after_mins, "webhooks": rule.webhooks.is_some(),
    })
}

fn conflict(e: sqlx::Error) -> StoreError {
    match &e {
        sqlx::Error::Database(db) if db.code().as_deref() == Some("23505") => {
            StoreError::Conflict("an alert rule already has that name".into())
        }
        _ => StoreError::from(e),
    }
}

impl Store {
    /// `id` is chosen by the caller, which seals the webhooks with it.
    pub async fn create_alert_rule(&self, actor: &Actor, id: Uuid, new: &NewAlertRule) -> Result<AlertRule> {
        let mut tx = self.begin().await?;
        let by = format!("{}:{}", actor.kind, actor.id);
        let row: AlertRule = sqlx::query_as(
            "INSERT INTO alert_rules (id, name, enabled, emails, kinds, repeat_after_mins, created_by, updated_by, webhooks) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $7, $8) RETURNING *",
        )
        .bind(id)
        .bind(&new.name)
        .bind(new.enabled)
        .bind(&new.emails)
        .bind(&new.kinds)
        .bind(new.repeat_after_mins)
        .bind(&by)
        .bind(&new.webhooks)
        .fetch_one(&mut *tx)
        .await
        .map_err(conflict)?;
        Self::audit(
            &mut tx,
            actor,
            "alert_rules.create",
            ("alert_rule", row.id.to_string()),
            (None, None),
            None,
            Some(snapshot(&row)),
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// `None` if there is no such rule.
    pub async fn replace_alert_rule(&self, actor: &Actor, id: Uuid, new: &NewAlertRule) -> Result<Option<AlertRule>> {
        let mut tx = self.begin().await?;
        let before: Option<AlertRule> = sqlx::query_as("SELECT * FROM alert_rules WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(before) = before else {
            return Ok(None);
        };
        actor.check_version(before.updated_at)?;
        let row: AlertRule = sqlx::query_as(
            "UPDATE alert_rules SET name = $2, enabled = $3, emails = $4, kinds = $5, repeat_after_mins = $6, \
             updated_by = $7, webhooks = $8, updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(&new.name)
        .bind(new.enabled)
        .bind(&new.emails)
        .bind(&new.kinds)
        .bind(new.repeat_after_mins)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .bind(&new.webhooks)
        .fetch_one(&mut *tx)
        .await
        .map_err(conflict)?;
        Self::audit(
            &mut tx,
            actor,
            "alert_rules.update",
            ("alert_rule", id.to_string()),
            (None, None),
            Some(snapshot(&before)),
            Some(snapshot(&row)),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(row))
    }

    pub async fn alert_rule(&self, id: Uuid) -> Result<Option<AlertRule>> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as("SELECT * FROM alert_rules WHERE id = $1").bind(id).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn list_alert_rules(&self) -> Result<Vec<AlertRule>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as("SELECT * FROM alert_rules ORDER BY name LIMIT 1000").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Answers whether there was one to remove. What it had been told is forgotten with it.
    pub async fn delete_alert_rule(&self, actor: &Actor, id: Uuid) -> Result<bool> {
        let mut tx = self.begin().await?;
        let before: Option<AlertRule> = sqlx::query_as("DELETE FROM alert_rules WHERE id = $1 RETURNING *")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(before) = before else {
            return Ok(false);
        };
        actor.check_version(before.updated_at)?;
        sqlx::query("DELETE FROM alert_state WHERE rule = $1").bind(id.to_string()).execute(&mut *tx).await?;
        Self::audit(
            &mut tx,
            actor,
            "alert_rules.delete",
            ("alert_rule", id.to_string()),
            (None, None),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Claims the sending of an alert about `fingerprint` to `rule`: the first to ask while it is
    /// new, and again once `repeat_after_mins` have passed since it was last sent. Answers whether
    /// this caller is to send it.
    pub async fn claim_alert(&self, rule: &str, fingerprint: &str, kind: &str, repeat_after_mins: i32) -> Result<bool> {
        let mut tx = self.begin().await?;
        let claimed: Option<bool> = sqlx::query_scalar(
            "INSERT INTO alert_state (rule, fingerprint, kind, active, last_sent_at) VALUES ($1, $2, $3, true, now()) \
             ON CONFLICT (rule, fingerprint) DO UPDATE SET active = true, last_sent_at = now(), \
                 first_at = CASE WHEN alert_state.active THEN alert_state.first_at ELSE now() END \
             WHERE NOT alert_state.active OR alert_state.last_sent_at <= now() - make_interval(mins => $4) \
             RETURNING true",
        )
        .bind(rule)
        .bind(fingerprint)
        .bind(kind)
        .bind(repeat_after_mins)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(claimed.unwrap_or(false))
    }

    /// Gives back a claim whose mail could not be sent, so that the next look sends it.
    pub async fn release_alert(&self, rule: &str, fingerprint: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query("UPDATE alert_state SET last_sent_at = '-infinity' WHERE rule = $1 AND fingerprint = $2")
            .bind(rule)
            .bind(fingerprint)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Marks an alert as over. Answers whether it had been sent and was still on, in which case this
    /// caller is to say that it is over.
    pub async fn resolve_alert(&self, rule: &str, fingerprint: &str) -> Result<bool> {
        let mut tx = self.begin().await?;
        let resolved: Option<bool> = sqlx::query_scalar(
            "UPDATE alert_state SET active = false WHERE rule = $1 AND fingerprint = $2 AND active \
             AND last_sent_at > '-infinity' RETURNING true",
        )
        .bind(rule)
        .bind(fingerprint)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(resolved.unwrap_or(false))
    }

    /// Undoes [`Store::resolve_alert`] when saying so could not be sent.
    pub async fn unresolve_alert(&self, rule: &str, fingerprint: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query("UPDATE alert_state SET active = true WHERE rule = $1 AND fingerprint = $2")
            .bind(rule)
            .bind(fingerprint)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The alerts still on for `kind`, by fingerprint, across rules: what may need resolving.
    pub async fn active_alerts(&self, kind: &str) -> Result<Vec<(String, String)>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as("SELECT rule, fingerprint FROM alert_state WHERE kind = $1 AND active")
            .bind(kind)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn record_alert_notification(&self, n: &NewAlertNotification) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "INSERT INTO alert_notifications (id, rule, kind, fingerprint, resolved, subject, body, recipients, status, error) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(Uuid::now_v7())
        .bind(&n.rule)
        .bind(&n.kind)
        .bind(&n.fingerprint)
        .bind(n.resolved)
        .bind(&n.subject)
        .bind(&n.body)
        .bind(n.recipients)
        .bind(if n.error.is_none() { "sent" } else { "failed" })
        .bind(&n.error)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Newest first.
    pub async fn list_alert_notifications(&self, kind: Option<&str>, page: Page) -> Result<Paged<AlertNotification>> {
        let mut tx = self.begin().await?;
        let rows: Vec<AlertNotification> = sqlx::query_as(
            "SELECT * FROM alert_notifications WHERE ($1::text IS NULL OR kind = $1) \
             AND ($2::uuid IS NULL OR id < $2) ORDER BY id DESC LIMIT $3",
        )
        .bind(kind)
        .bind(page.after)
        .bind(page.limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |n| n.id))
    }

    /// Forgets notifications older than 30 days, what rules no longer in use were told, and what was
    /// last sent more than 8 days ago. Anything still going on is sent again within 7, so nothing in
    /// progress is forgotten.
    pub async fn tidy_alerts(&self, rules_in_use: &[String]) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query("DELETE FROM alert_notifications WHERE created_at < now() - interval '30 days'")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "DELETE FROM alert_state WHERE NOT (rule = ANY ($1)) \
             OR (last_sent_at < now() - interval '8 days' AND last_sent_at > '-infinity')",
        )
        .bind(rules_in_use)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Per model group, since `since`: requests, those that failed through no fault of the caller
    /// (an answer of 500 or more), and those that answered successfully but took at least
    /// `slow_ms` to start answering (a stream's first token, or the whole answer otherwise).
    pub async fn group_health_since(&self, since: DateTime<Utc>, slow_ms: i64) -> Result<Vec<GroupHealth>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as(
            "SELECT model_group, count(*) AS requests, \
                 count(*) FILTER (WHERE http_status >= 500) AS failures, \
                 count(*) FILTER (WHERE status = 'success' AND \
                     coalesce(first_token_at, ended_at) - started_at >= make_interval(secs => $2::float8 / 1000)) AS slow \
             FROM request_logs WHERE started_at >= $1 AND model_group IS NOT NULL \
             GROUP BY model_group ORDER BY model_group",
        )
        .bind(since)
        .bind(slow_ms)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// One day's totals and its biggest spenders, from the daily rollups.
    pub async fn day_report(&self, day: NaiveDate) -> Result<DayReport> {
        let mut tx = self.begin().await?;
        let totals: (i64, i64, rust_decimal::Decimal, i64) = sqlx::query_as(
            "SELECT coalesce(sum(requests), 0)::bigint, coalesce(sum(failures), 0)::bigint, coalesce(sum(spend), 0), \
                 coalesce(sum(prompt_tokens + completion_tokens), 0)::bigint \
             FROM usage_daily WHERE day = $1 AND dimension_type = 'global'",
        )
        .bind(day)
        .fetch_one(&mut *tx)
        .await?;
        let top = |by: &str| {
            format!(
                "SELECT {by}::text AS name, sum(spend) AS spend, sum(requests)::bigint AS requests FROM usage_daily \
                 WHERE day = $1 AND dimension_type = 'global' GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT 5"
            )
        };
        let models: Vec<Spender> = sqlx::query_as(&top("model_group")).bind(day).fetch_all(&mut *tx).await?;
        let teams: Vec<Spender> = sqlx::query_as(
            "SELECT coalesce(t.name, CASE WHEN u.team_id = '00000000-0000-0000-0000-000000000000' THEN '(no team)' ELSE u.team_id::text END) AS name, \
                 sum(u.spend) AS spend, sum(u.requests)::bigint AS requests \
             FROM usage_daily u LEFT JOIN teams t ON t.id = u.team_id \
             WHERE u.day = $1 AND u.dimension_type = 'global' GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT 5",
        )
        .bind(day)
        .fetch_all(&mut *tx)
        .await?;
        let keys: Vec<Spender> = sqlx::query_as(
            "SELECT coalesce(k.name || ' (' || k.key_prefix || '...)', CASE WHEN u.api_key_id = '00000000-0000-0000-0000-000000000000' THEN '(master key)' ELSE u.api_key_id::text END) AS name, \
                 sum(u.spend) AS spend, sum(u.requests)::bigint AS requests \
             FROM usage_daily u LEFT JOIN api_keys k ON k.id = u.api_key_id \
             WHERE u.day = $1 AND u.dimension_type = 'global' GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT 5",
        )
        .bind(day)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(DayReport {
            day,
            requests: totals.0,
            failures: totals.1,
            spend: totals.2,
            tokens: totals.3,
            models,
            teams,
            keys,
        })
    }

    /// Claims `job` for `day`. Answers whether this caller is to do it: nobody has, and nobody
    /// claimed it within `retry_after_secs`.
    pub async fn claim_daily(&self, job: &str, day: NaiveDate, retry_after_secs: f64) -> Result<bool> {
        let mut tx = self.begin().await?;
        let claimed: Option<bool> = sqlx::query_scalar(
            "INSERT INTO scheduled_runs (job, day) VALUES ($1, $2) \
             ON CONFLICT (job, day) DO UPDATE SET claimed_at = now() \
             WHERE NOT scheduled_runs.done AND scheduled_runs.claimed_at <= now() - make_interval(secs => $3) \
             RETURNING true",
        )
        .bind(job)
        .bind(day)
        .bind(retry_after_secs)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(claimed.unwrap_or(false))
    }

    /// Marks `job` for `day` done, or gives the claim back so that the next look tries again.
    pub async fn finish_daily(&self, job: &str, day: NaiveDate, done: bool) -> Result<()> {
        let mut tx = self.begin().await?;
        if done {
            sqlx::query("UPDATE scheduled_runs SET done = true WHERE job = $1 AND day = $2")
                .bind(job)
                .bind(day)
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query("DELETE FROM scheduled_runs WHERE job = $1 AND day = $2 AND NOT done")
                .bind(job)
                .bind(day)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("DELETE FROM scheduled_runs WHERE day < current_date - 60").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}
