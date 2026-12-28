//! Recording what requests did. A batch commits as a whole, and only events not seen before add to
//! the daily totals, so delivering an event twice changes nothing.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{Result, Store};

/// One finished request.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UsageEvent {
    pub request_id: Uuid,
    pub started_at: DateTime<Utc>,
    pub first_token_at: Option<DateTime<Utc>>,
    pub ended_at: DateTime<Utc>,
    pub call_type: String,
    pub status: String,
    pub http_status: u16,
    pub error_code: Option<String>,
    pub api_key_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    pub end_user: Option<String>,
    pub requested_model: Option<String>,
    pub model_group: Option<String>,
    pub deployment_id: Option<String>,
    pub provider: Option<String>,
    pub upstream_model: Option<String>,
    pub attempts: u32,
    pub fallbacks: Vec<String>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub usage_estimated: bool,
    pub cost: Option<Decimal>,
    pub cost_breakdown: Option<Value>,
    pub stream: bool,
    pub tags: Vec<String>,
    pub session_id: Option<String>,
    pub client_ip: Option<String>,
    /// Only with `usage.store_error_messages`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// Answered from the response cache, without calling a provider.
    #[serde(default)]
    pub cache_hit: bool,
    /// What the cache spared this request, which for embeddings can be part of it.
    #[serde(default)]
    pub saved_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_cost: Option<Decimal>,
    /// Access groups whose budgets this counts towards. Not stored on the log.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub access_groups: Vec<String>,
    /// Only with `usage.store_bodies`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_body: Option<Value>,
    /// What each guardrail made of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guardrails: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DailyKey {
    day: NaiveDate,
    dimension_type: &'static str,
    dimension_id: String,
    api_key_id: Uuid,
    team_id: Uuid,
    project_id: Uuid,
    organization_id: Uuid,
    model_group: String,
    deployment_id: String,
    provider: String,
    call_type: String,
}

#[derive(Debug, Clone, Default)]
struct DailyTotals {
    prompt_tokens: u64,
    completion_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    reasoning_tokens: u64,
    spend: Decimal,
    cache_savings: Decimal,
    requests: u64,
    successes: u64,
    failures: u64,
    total_latency_ms: u64,
}

impl UsageEvent {
    /// What reading the prompt from a provider's cache saved, as its cost breakdown records it.
    fn prompt_cache_saved(&self) -> Decimal {
        let saved = self.cost_breakdown.as_ref().and_then(|b| b.get("cache_saved"));
        let parsed = match saved {
            Some(Value::String(text)) => text.parse().ok(),
            Some(Value::Number(n)) => n.to_string().parse().ok(),
            _ => None,
        };
        parsed.unwrap_or_default()
    }

    /// Everything this event counts towards.
    fn dimensions(&self) -> Vec<(&'static str, String)> {
        let mut out = vec![("global", String::new())];
        out.extend(self.api_key_id.map(|id| ("key", id.to_string())));
        out.extend(self.user_id.map(|id| ("user", id.to_string())));
        out.extend(self.team_id.map(|id| ("team", id.to_string())));
        out.extend(self.project_id.map(|id| ("project", id.to_string())));
        out.extend(self.organization_id.map(|id| ("organization", id.to_string())));
        out.extend(self.end_user.clone().map(|id| ("customer", id)));
        let mut tags = self.tags.clone();
        tags.sort();
        tags.dedup();
        out.extend(tags.into_iter().map(|tag| ("tag", tag)));
        out
    }
}

fn add_to_totals(totals: &mut BTreeMap<DailyKey, DailyTotals>, event: &UsageEvent) {
    let or_zero = |id: Option<Uuid>| id.unwrap_or(Uuid::nil());
    let text = |value: &Option<String>| value.clone().unwrap_or_default();
    let success = event.status == "success";
    let latency = (event.ended_at - event.started_at).num_milliseconds().max(0) as u64;
    let saved = event.saved_cost.unwrap_or_default() + event.prompt_cache_saved();
    for (dimension_type, dimension_id) in event.dimensions() {
        let key = DailyKey {
            day: event.started_at.date_naive(),
            dimension_type,
            dimension_id,
            api_key_id: or_zero(event.api_key_id),
            team_id: or_zero(event.team_id),
            project_id: or_zero(event.project_id),
            organization_id: or_zero(event.organization_id),
            model_group: text(&event.model_group),
            deployment_id: text(&event.deployment_id),
            provider: text(&event.provider),
            call_type: event.call_type.clone(),
        };
        let row = totals.entry(key).or_default();
        row.prompt_tokens += event.prompt_tokens;
        row.completion_tokens += event.completion_tokens;
        row.cache_read_tokens += event.cache_read_tokens;
        row.cache_write_tokens += event.cache_write_tokens;
        row.reasoning_tokens += event.reasoning_tokens;
        row.spend += event.cost.unwrap_or_default();
        row.cache_savings += saved;
        row.requests += 1;
        row.successes += u64::from(success);
        row.failures += u64::from(!success);
        row.total_latency_ms += latency;
    }
}

/// The columns of `request_logs`, in the shape `jsonb_to_recordset` reads.
const LOG_COLUMNS: &str = "request_id uuid, started_at timestamptz, first_token_at timestamptz, ended_at timestamptz, \
     call_type text, status text, http_status integer, error_code text, api_key_id uuid, user_id uuid, team_id uuid, \
     project_id uuid, organization_id uuid, end_user text, requested_model text, model_group text, deployment_id text, \
     provider text, upstream_model text, attempts integer, fallbacks text[], prompt_tokens bigint, completion_tokens bigint, \
     cache_read_tokens bigint, cache_write_tokens bigint, reasoning_tokens bigint, usage_estimated boolean, cost numeric, \
     cost_breakdown jsonb, stream boolean, tags text[], session_id text, client_ip text, request_body jsonb, response_body jsonb, error_message text, trace_id text, cache_hit boolean, saved_tokens bigint, saved_cost numeric, guardrails jsonb";

const LOG_NAMES: &str = "request_id, started_at, first_token_at, ended_at, call_type, status, http_status, error_code, \
     api_key_id, user_id, team_id, project_id, organization_id, end_user, requested_model, model_group, deployment_id, \
     provider, upstream_model, attempts, fallbacks, prompt_tokens, completion_tokens, cache_read_tokens, \
     cache_write_tokens, reasoning_tokens, usage_estimated, cost, cost_breakdown, stream, tags, session_id, client_ip, request_body, response_body, error_message, trace_id, cache_hit, saved_tokens, saved_cost, guardrails";

impl Store {
    /// Writes a batch in one transaction. Answers how many events were new.
    pub async fn record_usage(&self, events: &[UsageEvent]) -> Result<usize> {
        Ok(self.record_usage_new(events).await?.len())
    }

    /// Records `events` like [`Store::record_usage`], answering which of them (by position) were new,
    /// so that what follows recording, such as exporting, happens once for each.
    pub async fn record_usage_new(&self, events: &[UsageEvent]) -> Result<Vec<usize>> {
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.begin().await?;
        // New rows are told apart by request id alone: the database keeps times to the microsecond,
        // and a clock that reads nanoseconds (Linux's) would never match what it hands back.
        let inserted: std::collections::HashSet<Uuid> = sqlx::query_scalar(&format!(
            "INSERT INTO request_logs ({LOG_NAMES}) SELECT {LOG_NAMES} FROM jsonb_to_recordset($1) AS e({LOG_COLUMNS}) \
             ON CONFLICT (request_id, started_at) DO NOTHING RETURNING request_id"
        ))
        .bind(serde_json::to_value(events).unwrap_or(Value::Null))
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        // Only what was actually new adds to the totals. That is what makes a replay harmless.
        let mut totals = BTreeMap::new();
        let mut seen = std::collections::HashSet::new();
        let mut new_events = Vec::with_capacity(inserted.len());
        let mut new_positions = Vec::with_capacity(inserted.len());
        for (position, event) in events.iter().enumerate() {
            if inserted.contains(&event.request_id) && seen.insert(event.request_id) {
                add_to_totals(&mut totals, event);
                new_events.push(event);
                new_positions.push(position);
            }
        }
        Self::add_budget_spend(&mut tx, &new_events).await?;
        // In key order, so that concurrent writers lock rows in the same order and cannot deadlock.
        let rows: Vec<Value> = totals
            .iter()
            .map(|(k, t)| {
                json!({
                    "day": k.day, "dimension_type": k.dimension_type, "dimension_id": k.dimension_id,
                    "api_key_id": k.api_key_id, "team_id": k.team_id, "project_id": k.project_id,
                    "organization_id": k.organization_id, "model_group": k.model_group,
                    "deployment_id": k.deployment_id, "provider": k.provider, "call_type": k.call_type,
                    "prompt_tokens": t.prompt_tokens, "completion_tokens": t.completion_tokens,
                    "cache_read_tokens": t.cache_read_tokens, "cache_write_tokens": t.cache_write_tokens,
                    "reasoning_tokens": t.reasoning_tokens, "spend": t.spend.to_string(),
                    "cache_savings": t.cache_savings.to_string(), "requests": t.requests,
                    "successes": t.successes, "failures": t.failures, "total_latency_ms": t.total_latency_ms,
                })
            })
            .collect();
        if !rows.is_empty() {
            sqlx::query(
                "INSERT INTO usage_daily (day, dimension_type, dimension_id, api_key_id, team_id, project_id, organization_id, \
                   model_group, deployment_id, provider, call_type, prompt_tokens, completion_tokens, cache_read_tokens, \
                   cache_write_tokens, reasoning_tokens, spend, cache_savings, requests, successes, failures, total_latency_ms) \
                 SELECT * FROM jsonb_to_recordset($1) AS r(day date, dimension_type text, dimension_id text, api_key_id uuid, \
                   team_id uuid, project_id uuid, organization_id uuid, model_group text, deployment_id text, provider text, \
                   call_type text, prompt_tokens bigint, completion_tokens bigint, cache_read_tokens bigint, \
                   cache_write_tokens bigint, reasoning_tokens bigint, spend numeric, cache_savings numeric, requests bigint, successes bigint, \
                   failures bigint, total_latency_ms bigint) \
                 ON CONFLICT (day, dimension_type, dimension_id, api_key_id, team_id, project_id, organization_id, model_group, \
                   deployment_id, provider, call_type) DO UPDATE SET \
                   prompt_tokens = usage_daily.prompt_tokens + EXCLUDED.prompt_tokens, \
                   completion_tokens = usage_daily.completion_tokens + EXCLUDED.completion_tokens, \
                   cache_read_tokens = usage_daily.cache_read_tokens + EXCLUDED.cache_read_tokens, \
                   cache_write_tokens = usage_daily.cache_write_tokens + EXCLUDED.cache_write_tokens, \
                   reasoning_tokens = usage_daily.reasoning_tokens + EXCLUDED.reasoning_tokens, \
                   spend = usage_daily.spend + EXCLUDED.spend, cache_savings = usage_daily.cache_savings + EXCLUDED.cache_savings, \
                   requests = usage_daily.requests + EXCLUDED.requests, \
                   successes = usage_daily.successes + EXCLUDED.successes, failures = usage_daily.failures + EXCLUDED.failures, \
                   total_latency_ms = usage_daily.total_latency_ms + EXCLUDED.total_latency_ms",
            )
            .bind(Value::Array(rows))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(new_positions)
    }

    /// Removes stored bodies older than this, leaving the rest of each log entry. Answers how many.
    pub async fn clear_old_bodies(&self, days: i64) -> Result<u64> {
        let mut tx = self.begin().await?;
        let done = sqlx::query(
            "UPDATE request_logs SET request_body = NULL, response_body = NULL \
             WHERE started_at < now() - make_interval(days => $1::int) \
             AND (request_body IS NOT NULL OR response_body IS NOT NULL)",
        )
        .bind(days as i32)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected())
    }

    /// Removes daily totals older than this. Answers how many rows.
    pub async fn drop_old_daily_totals(&self, days: i64) -> Result<u64> {
        let mut tx = self.begin().await?;
        let done = sqlx::query("DELETE FROM usage_daily WHERE day < (now() AT TIME ZONE 'UTC')::date - $1::int")
            .bind(days as i32)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected())
    }

    /// Makes partitions for today and the next few days, and drops those past retention.
    pub async fn maintain_log_partitions(&self, days_ahead: i64, retention_days: i64) -> Result<i32> {
        let mut tx = self.begin().await?;
        // One at a time: instances starting together would otherwise deadlock making the same partitions.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('lv_log_partitions'))").execute(&mut *tx).await?;
        sqlx::query("SELECT lv_ensure_log_partition((now()::date + d)::date) FROM generate_series(0, $1::int) AS d")
            .bind(days_ahead as i32)
            .execute(&mut *tx)
            .await?;
        let dropped: i32 = sqlx::query_scalar("SELECT lv_drop_old_log_partitions((now()::date - $1::int)::date)")
            .bind(retention_days as i32)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(dropped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_count_towards_every_dimension_they_have() {
        let event = UsageEvent {
            team_id: Some(Uuid::nil()),
            end_user: Some("c".into()),
            tags: vec!["a".into(), "b".into(), "a".into()],
            ..Default::default()
        };
        let kinds: Vec<&str> = event.dimensions().iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, ["global", "team", "customer", "tag", "tag"], "a repeated tag counts once");
    }
}
