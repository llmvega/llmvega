//! Reading back what requests did: totals, the request log, sessions, tags and exports. Every read
//! takes the [`Visibility`] of the permission it serves, within what row-level security allows.

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Postgres, QueryBuilder};
use uuid::Uuid;

use crate::{Actor, Page, Paged, Result, Store, StoreError, Visibility, paged, snapshot};

/// The most rows one totals query answers.
pub const USAGE_ROW_LIMIT: usize = 10_000;

/// Everything `usage_daily` can total.
pub const USAGE_METRICS: [&str; 12] = [
    "spend",
    "cache_savings",
    "requests",
    "successes",
    "failures",
    "prompt_tokens",
    "completion_tokens",
    "total_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "reasoning_tokens",
    "avg_latency_ms",
];

fn metric_sql(name: &str) -> Option<&'static str> {
    Some(match name {
        "spend" => "trim_scale(sum(spend))::text AS spend",
        "cache_savings" => "trim_scale(sum(cache_savings))::text AS cache_savings",
        "requests" => "sum(requests)::bigint AS requests",
        "successes" => "sum(successes)::bigint AS successes",
        "failures" => "sum(failures)::bigint AS failures",
        "prompt_tokens" => "sum(prompt_tokens)::bigint AS prompt_tokens",
        "completion_tokens" => "sum(completion_tokens)::bigint AS completion_tokens",
        "total_tokens" => "sum(prompt_tokens + completion_tokens)::bigint AS total_tokens",
        "cache_read_tokens" => "sum(cache_read_tokens)::bigint AS cache_read_tokens",
        "cache_write_tokens" => "sum(cache_write_tokens)::bigint AS cache_write_tokens",
        "reasoning_tokens" => "sum(reasoning_tokens)::bigint AS reasoning_tokens",
        "avg_latency_ms" => {
            "round(sum(total_latency_ms)::numeric / nullif(sum(requests), 0), 1)::float8 AS avg_latency_ms"
        }
        _ => return None,
    })
}

/// A grouping, as a column. Only these strings ever reach the query.
fn group_sql(name: &str) -> Option<&'static str> {
    Some(match name {
        "day" => "day::text AS day",
        "model_group" => "nullif(model_group, '') AS model_group",
        "provider" => "nullif(provider, '') AS provider",
        "deployment" => "nullif(deployment_id, '') AS deployment",
        "call_type" => "call_type",
        "key" => "nullif(api_key_id, '00000000-0000-0000-0000-000000000000'::uuid) AS key",
        "team" => "nullif(team_id, '00000000-0000-0000-0000-000000000000'::uuid) AS team",
        "project" => "nullif(project_id, '00000000-0000-0000-0000-000000000000'::uuid) AS project",
        "organization" => "nullif(organization_id, '00000000-0000-0000-0000-000000000000'::uuid) AS organization",
        "user" => "dimension_id AS \"user\"",
        "customer" => "dimension_id AS customer",
        "tag" => "dimension_id AS tag",
        _ => return None,
    })
}

/// What to total. An event is stored once under each thing it belongs to, so a query reads exactly
/// one of those views: naming a user, customer or tag selects that view, and otherwise it is `global`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UsageQuery {
    /// First day, UTC.
    pub from: NaiveDate,
    /// Last day, UTC, included.
    pub to: NaiveDate,
    /// From `spend`, `cache_savings`, `requests`, `successes`, `failures`, `prompt_tokens`, `completion_tokens`,
    /// `total_tokens`, `cache_read_tokens`, `cache_write_tokens`, `reasoning_tokens`, `avg_latency_ms`.
    /// All of them if empty.
    #[serde(default)]
    pub metrics: Vec<String>,
    /// From `day`, `model_group`, `provider`, `deployment`, `call_type`, `key`, `team`, `project`,
    /// `organization`, and one of `user`, `customer` and `tag`.
    #[serde(default)]
    pub group_by: Vec<String>,
    #[serde(default)]
    pub filters: UsageFilters,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UsageFilters {
    #[serde(default)]
    pub key: Vec<Uuid>,
    #[serde(default)]
    pub team: Vec<Uuid>,
    #[serde(default)]
    pub project: Vec<Uuid>,
    #[serde(default)]
    pub organization: Vec<Uuid>,
    #[serde(default)]
    pub user: Vec<Uuid>,
    #[serde(default)]
    pub customer: Vec<String>,
    #[serde(default)]
    pub tag: Vec<String>,
    #[serde(default)]
    pub model_group: Vec<String>,
    #[serde(default)]
    pub provider: Vec<String>,
    #[serde(default)]
    pub deployment: Vec<String>,
    #[serde(default)]
    pub call_type: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct UsageReport {
    pub data: Vec<Value>,
    /// Which view was read: `global`, `user`, `customer` or `tag`.
    pub dimension: String,
    /// More rows matched than one answer holds. Narrow the query, or export it.
    pub truncated: bool,
}

impl UsageQuery {
    /// Which stored view answers this, or why nothing can.
    fn dimension(&self) -> Result<&'static str> {
        let named = |group: &str, filtered: bool| self.group_by.iter().any(|g| g == group) || filtered;
        let views: Vec<&'static str> = [
            ("user", named("user", !self.filters.user.is_empty())),
            ("customer", named("customer", !self.filters.customer.is_empty())),
            ("tag", named("tag", !self.filters.tag.is_empty())),
        ]
        .into_iter()
        .filter(|(_, wanted)| *wanted)
        .map(|(view, _)| view)
        .collect();
        match views.as_slice() {
            [] => Ok("global"),
            [view] => Ok(view),
            _ => Err(StoreError::Invalid("a query can name only one of user, customer and tag".into())),
        }
    }

    /// Whether this query can be answered.
    pub fn check(&self) -> Result<()> {
        if self.from > self.to {
            return Err(StoreError::Invalid("`from` is after `to`".into()));
        }
        if (self.to - self.from).num_days() > 366 {
            return Err(StoreError::Invalid("a query spans at most 366 days".into()));
        }
        if let Some(bad) = self.metrics.iter().find(|m| metric_sql(m).is_none()) {
            return Err(StoreError::Invalid(format!("unknown metric `{bad}`")));
        }
        if let Some(bad) = self.group_by.iter().find(|g| group_sql(g).is_none()) {
            return Err(StoreError::Invalid(format!("cannot group by `{bad}`")));
        }
        let mut distinct = self.group_by.clone();
        distinct.sort();
        distinct.dedup();
        if distinct.len() != self.group_by.len() {
            return Err(StoreError::Invalid("`group_by` names something twice".into()));
        }
        self.dimension().map(|_| ())
    }

    /// The column names of an answer, in order.
    pub fn columns(&self) -> Vec<String> {
        let metrics: Vec<String> =
            if self.metrics.is_empty() { USAGE_METRICS.map(String::from).to_vec() } else { self.metrics.clone() };
        self.group_by.iter().cloned().chain(metrics).collect()
    }
}

fn any_of<'a, T>(q: &mut QueryBuilder<'a, Postgres>, column: &str, values: &'a [T])
where
    &'a [T]: sqlx::Encode<'a, Postgres> + sqlx::Type<Postgres>,
    T: 'a,
{
    if !values.is_empty() {
        q.push(" AND ").push(column).push(" = ANY(").push_bind(values).push(")");
    }
}

/// A single row of the request log, without its bodies.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct RequestLog {
    pub request_id: Uuid,
    pub started_at: DateTime<Utc>,
    pub first_token_at: Option<DateTime<Utc>>,
    pub ended_at: DateTime<Utc>,
    pub call_type: String,
    pub status: String,
    pub http_status: i32,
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
    pub attempts: i32,
    pub fallbacks: Vec<String>,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub usage_estimated: bool,
    #[schemars(with = "Option<String>")]
    pub cost: Option<Decimal>,
    pub cost_breakdown: Option<Value>,
    pub stream: bool,
    pub tags: Vec<String>,
    pub session_id: Option<String>,
    pub client_ip: Option<String>,
    /// Only with `usage.store_error_messages`.
    pub error_message: Option<String>,
    pub trace_id: Option<String>,
    /// Answered from the response cache, without calling a provider.
    pub cache_hit: bool,
    pub saved_tokens: i64,
    #[schemars(with = "Option<String>")]
    pub saved_cost: Option<Decimal>,
    /// What each guardrail made of it: guardrail, phase, result, milliseconds.
    pub guardrails: Option<Value>,
}

const LOG_FIELDS: &str = "request_id, started_at, first_token_at, ended_at, call_type, status, http_status, error_code, \
     api_key_id, user_id, team_id, project_id, organization_id, end_user, requested_model, model_group, deployment_id, \
     provider, upstream_model, attempts, fallbacks, prompt_tokens, completion_tokens, cache_read_tokens, \
     cache_write_tokens, reasoning_tokens, usage_estimated, cost, cost_breakdown, stream, tags, session_id, client_ip, error_message, trace_id, cache_hit, saved_tokens, saved_cost, guardrails";

const LOG_VISIBLE: &str =
    "($1 OR organization_id = ANY($2) OR team_id = ANY($3) OR project_id = ANY($4) OR user_id = $5)";

/// Follows [`LOG_VISIBLE`], using the parameters [`bind_log_filter`] sets.
const LOG_MATCHES: &str = "AND ($6::timestamptz IS NULL OR started_at >= $6) \
     AND ($7::timestamptz IS NULL OR started_at < $7) \
     AND ($8::uuid IS NULL OR api_key_id = $8) AND ($9::uuid IS NULL OR user_id = $9) \
     AND ($10::uuid IS NULL OR team_id = $10) AND ($11::uuid IS NULL OR project_id = $11) \
     AND ($12::uuid IS NULL OR organization_id = $12) AND ($13::text IS NULL OR end_user = $13) \
     AND ($14::text IS NULL OR session_id = $14) \
     AND ($15::text IS NULL OR requested_model = $15 OR model_group = $15) \
     AND ($16::text IS NULL OR provider = $16) AND ($17::text IS NULL OR status = $17) \
     AND ($18::text IS NULL OR tags @> ARRAY[$18]) AND ($19::text IS NULL OR error_code = $19)";

fn bind_log_filter<'q, O>(
    query: sqlx::query::QueryAs<'q, Postgres, O, sqlx::postgres::PgArguments>,
    vis: &'q Visibility,
    filter: &'q RequestFilter,
) -> sqlx::query::QueryAs<'q, Postgres, O, sqlx::postgres::PgArguments> {
    query
        .bind(vis.all)
        .bind(&vis.org_ids)
        .bind(&vis.team_ids)
        .bind(&vis.project_ids)
        .bind(vis.user_id)
        .bind(filter.from)
        .bind(filter.to)
        .bind(filter.key_id)
        .bind(filter.user_id)
        .bind(filter.team_id)
        .bind(filter.project_id)
        .bind(filter.organization_id)
        .bind(&filter.end_user)
        .bind(&filter.session_id)
        .bind(&filter.model)
        .bind(&filter.provider)
        .bind(&filter.status)
        .bind(&filter.tag)
        .bind(&filter.error_code)
}

/// How many failed in the same way, on one day.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct ErrorSummary {
    pub day: NaiveDate,
    pub error_code: Option<String>,
    pub http_status: i32,
    pub model_group: Option<String>,
    pub provider: Option<String>,
    pub deployment_id: Option<String>,
    pub requests: i64,
}

/// How one deployment has been doing. Latency is of requests that succeeded.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct ModelMetrics {
    pub model_group: Option<String>,
    pub deployment_id: Option<String>,
    pub provider: Option<String>,
    pub requests: i64,
    pub failures: i64,
    pub latency_p50_ms: Option<f64>,
    pub latency_p95_ms: Option<f64>,
    pub latency_p99_ms: Option<f64>,
    /// Time to first token, of streams.
    pub first_token_p50_ms: Option<f64>,
    pub first_token_p95_ms: Option<f64>,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    /// Tokens written per second, over the time requests that wrote any took.
    pub tokens_per_second: Option<f64>,
}

/// The most groups a report on models returns.
const MODEL_METRICS_LIMIT: i64 = 500;

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequestFilter {
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub key_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    pub end_user: Option<String>,
    pub session_id: Option<String>,
    /// The model asked for, or the group that served it.
    pub model: Option<String>,
    pub provider: Option<String>,
    /// `success`, `error` or `client_disconnected`.
    pub status: Option<String>,
    pub tag: Option<String>,
    /// The error's code, such as `rate_limit_exceeded`.
    pub error_code: Option<String>,
}

/// What an erasure removed.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Erased {
    pub request_logs: i64,
    pub stored_responses: i64,
    /// An end user's own daily totals; others hold no one's content and stay.
    pub daily_totals: i64,
}

/// Where to carry on from in the request log.
pub type RequestCursor = (DateTime<Utc>, Uuid);

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SessionSummary {
    pub session_id: String,
    pub requests: i64,
    pub failures: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    /// Requests with no known price add nothing here.
    pub spend: String,
    pub first_request_at: DateTime<Utc>,
    pub last_request_at: DateTime<Utc>,
    pub models: Vec<String>,
}

/// A registered tag.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct Tag {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub metadata: Value,
    pub organization_id: Option<Uuid>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// An export without its result.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct Export {
    pub id: Uuid,
    pub kind: String,
    pub format: String,
    pub query: Value,
    pub status: String,
    pub error: Option<String>,
    pub row_count: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

const EXPORT_FIELDS: &str = "id, kind, format, query, status, error, row_count, created_at, finished_at";

/// How long an unfinished export may stay so before it counts as lost with its instance.
const EXPORT_ABANDONED_AFTER: &str = "1 hour";
/// How long a finished one is kept.
const EXPORT_KEPT_FOR: &str = "7 days";

impl Store {
    /// Totals by day, group and filter.
    pub async fn query_usage(&self, vis: &Visibility, query: &UsageQuery) -> Result<UsageReport> {
        query.check()?;
        let mut dimension = query.dimension()?;
        let users: Vec<String> = query.filters.user.iter().map(Uuid::to_string).collect();
        let only_own = !vis.all && vis.org_ids.is_empty() && vis.team_ids.is_empty() && vis.project_ids.is_empty();
        if only_own {
            // Their rows are in the view of them. Any other view shows them nothing.
            if vis.user_id.is_some() && dimension == "global" {
                dimension = "user";
            }
        }
        let mut q: QueryBuilder<Postgres> = QueryBuilder::new("SELECT to_jsonb(r) FROM (SELECT ");
        let mut first = true;
        let groups: Vec<&str> = query.group_by.iter().filter_map(|g| group_sql(g)).collect();
        for column in &groups {
            if !first {
                q.push(", ");
            }
            q.push(*column);
            first = false;
        }
        let columns = query.columns();
        for metric in columns.iter().filter_map(|c| metric_sql(c)) {
            if !first {
                q.push(", ");
            }
            q.push(metric);
            first = false;
        }
        q.push(" FROM usage_daily WHERE dimension_type = ").push_bind(dimension);
        q.push(" AND day >= ").push_bind(query.from).push(" AND day <= ").push_bind(query.to);
        q.push(" AND (").push_bind(vis.all);
        q.push(" OR organization_id = ANY(").push_bind(&vis.org_ids).push(")");
        q.push(" OR team_id = ANY(").push_bind(&vis.team_ids).push(")");
        q.push(" OR project_id = ANY(").push_bind(&vis.project_ids).push(")");
        q.push(" OR (dimension_type = 'user' AND dimension_id = ")
            .push_bind(vis.user_id.map(|u| u.to_string()))
            .push("))");
        let f = &query.filters;
        any_of(&mut q, "api_key_id", &f.key);
        any_of(&mut q, "team_id", &f.team);
        any_of(&mut q, "project_id", &f.project);
        any_of(&mut q, "organization_id", &f.organization);
        any_of(&mut q, "model_group", &f.model_group);
        any_of(&mut q, "provider", &f.provider);
        any_of(&mut q, "deployment_id", &f.deployment);
        any_of(&mut q, "call_type", &f.call_type);
        match dimension {
            "user" => any_of(&mut q, "dimension_id", &users),
            "customer" => any_of(&mut q, "dimension_id", &f.customer),
            "tag" => any_of(&mut q, "dimension_id", &f.tag),
            _ => {}
        }
        if !groups.is_empty() {
            q.push(" GROUP BY ");
            for n in 1..=groups.len() {
                if n > 1 {
                    q.push(", ");
                }
                q.push(n.to_string());
            }
            q.push(" ORDER BY ");
            for n in 1..=groups.len() {
                if n > 1 {
                    q.push(", ");
                }
                q.push(n.to_string());
            }
        }
        q.push(" LIMIT ").push_bind((USAGE_ROW_LIMIT + 1) as i64).push(") r");
        let mut tx = self.begin_read().await?;
        let mut data: Vec<Value> = q.build_query_scalar().fetch_all(&mut *tx).await?;
        tx.commit().await?;
        // A total over nothing is one row of nulls. There was nothing to total.
        if groups.is_empty()
            && data.iter().all(|row| row.get("requests").is_some_and(Value::is_null) || row_is_empty(row))
        {
            data.clear();
        }
        let truncated = data.len() > USAGE_ROW_LIMIT;
        data.truncate(USAGE_ROW_LIMIT);
        Ok(UsageReport { data, dimension: dimension.to_string(), truncated })
    }

    /// One page of the request log, newest first.
    pub async fn list_requests(
        &self,
        vis: &Visibility,
        filter: &RequestFilter,
        cursor: Option<RequestCursor>,
        limit: i64,
    ) -> Result<(Vec<RequestLog>, Option<RequestCursor>)> {
        self.search_requests(vis, filter, None, cursor, limit).await
    }

    /// One page of the request log, newest first, and with `body` only the requests whose stored
    /// request or response holds that text, ignoring case, among those whose bodies the second
    /// visibility lets the caller read. Others never match, so a search cannot tell what they said.
    pub async fn search_requests(
        &self,
        vis: &Visibility,
        filter: &RequestFilter,
        body: Option<(&str, &Visibility)>,
        cursor: Option<RequestCursor>,
        limit: i64,
    ) -> Result<(Vec<RequestLog>, Option<RequestCursor>)> {
        let limit = limit.clamp(1, 1000);
        let mut tx = self.begin_read().await?;
        let query = format!(
            "SELECT {LOG_FIELDS} FROM request_logs WHERE {LOG_VISIBLE} {LOG_MATCHES} \
             AND ($20::timestamptz IS NULL OR (started_at, request_id) < ($20, $21)) \
             AND ($23::text IS NULL OR (\
               ($24 OR organization_id = ANY($25) OR team_id = ANY($26) OR project_id = ANY($27) OR user_id = $28) \
               AND (request_body::text ILIKE '%' || $23 || '%' ESCAPE '\\' \
                 OR response_body::text ILIKE '%' || $23 || '%' ESCAPE '\\'))) \
             ORDER BY started_at DESC, request_id DESC LIMIT $22"
        );
        let readable = body.map(|(_, v)| v);
        let mut rows: Vec<RequestLog> = bind_log_filter(sqlx::query_as(&query), vis, filter)
            .bind(cursor.map(|c| c.0))
            .bind(cursor.map(|c| c.1))
            .bind(limit + 1)
            .bind(body.map(|(text, _)| crate::escape_like(text)))
            .bind(readable.is_some_and(|v| v.all))
            .bind(readable.map(|v| v.org_ids.clone()).unwrap_or_default())
            .bind(readable.map(|v| v.team_ids.clone()).unwrap_or_default())
            .bind(readable.map(|v| v.project_ids.clone()).unwrap_or_default())
            .bind(readable.and_then(|v| v.user_id))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        let more = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        let next = if more { rows.last().map(|r| (r.started_at, r.request_id)) } else { None };
        Ok((rows, next))
    }

    /// Removes the requests the filter matches, with what was said in them, among those `vis` reaches,
    /// and the responses stored for the same key, person or organization. Daily totals stay, as they
    /// hold no content, except an end user's own. Recorded in the audit log, with what was removed.
    pub async fn erase_requests(&self, actor: &Actor, vis: &Visibility, filter: &RequestFilter) -> Result<Erased> {
        let mut tx = self.begin().await?;
        let query = format!(
            "WITH gone AS (DELETE FROM request_logs WHERE {LOG_VISIBLE} {LOG_MATCHES} RETURNING 1) \
             SELECT count(*) FROM gone"
        );
        let (request_logs,): (i64,) = bind_log_filter(sqlx::query_as(&query), vis, filter).fetch_one(&mut *tx).await?;
        let stored_responses =
            if filter.key_id.is_some() || filter.user_id.is_some() || filter.organization_id.is_some() {
                sqlx::query_scalar(
                    "WITH gone AS (DELETE FROM stored_responses WHERE \
                   ($1 OR organization_id = ANY($2) OR team_id = ANY($3) OR project_id = ANY($4)) \
                   AND ($5::uuid IS NULL OR key_id = $5) AND ($6::uuid IS NULL OR user_id = $6) \
                   AND ($7::uuid IS NULL OR organization_id = $7) \
                   AND ($8::timestamptz IS NULL OR created_at >= $8) AND ($9::timestamptz IS NULL OR created_at < $9) \
                   RETURNING 1) SELECT count(*) FROM gone",
                )
                .bind(vis.all)
                .bind(&vis.org_ids)
                .bind(&vis.team_ids)
                .bind(&vis.project_ids)
                .bind(filter.key_id)
                .bind(filter.user_id)
                .bind(filter.organization_id)
                .bind(filter.from)
                .bind(filter.to)
                .fetch_one(&mut *tx)
                .await?
            } else {
                0
            };
        let daily_totals = match &filter.end_user {
            Some(end_user) => {
                sqlx::query_scalar(
                    "WITH gone AS (DELETE FROM usage_daily WHERE dimension_type = 'customer' AND dimension_id = $1 \
                       AND ($2 OR organization_id = ANY($3)) \
                       AND ($4::timestamptz IS NULL OR day >= ($4 AT TIME ZONE 'UTC')::date) \
                       AND ($5::timestamptz IS NULL OR day < ($5 AT TIME ZONE 'UTC')::date) \
                       RETURNING 1) SELECT count(*) FROM gone",
                )
                .bind(end_user)
                .bind(vis.all)
                .bind(&vis.org_ids)
                .bind(filter.from)
                .bind(filter.to)
                .fetch_one(&mut *tx)
                .await?
            }
            None => 0,
        };
        let out = Erased { request_logs, stored_responses, daily_totals };
        let target = [
            filter.key_id.map(|v| format!("key:{v}")),
            filter.user_id.map(|v| format!("user:{v}")),
            filter.organization_id.map(|v| format!("organization:{v}")),
            filter.end_user.as_ref().map(|v| format!("end_user:{v}")),
        ];
        let target: Vec<String> = target.into_iter().flatten().collect();
        Self::audit(
            &mut tx,
            actor,
            "requests.erase",
            ("requests", target.join(",")),
            (filter.organization_id, None),
            Some(json!({"from": filter.from, "to": filter.to})),
            Some(snapshot(&out)),
        )
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Failures grouped by day and by how they failed, most common first.
    pub async fn error_summary(&self, vis: &Visibility, filter: &RequestFilter) -> Result<Vec<ErrorSummary>> {
        let query = format!(
            "SELECT (started_at AT TIME ZONE 'UTC')::date AS day, error_code, http_status, model_group, provider, \
             deployment_id, count(*) AS requests FROM request_logs \
             WHERE status = 'error' AND {LOG_VISIBLE} {LOG_MATCHES} \
             GROUP BY 1, 2, 3, 4, 5, 6 ORDER BY day DESC, requests DESC LIMIT {MODEL_METRICS_LIMIT}"
        );
        let mut tx = self.begin_read().await?;
        let rows = bind_log_filter(sqlx::query_as(&query), vis, filter).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// What the response cache has done, per model group.
    pub async fn cache_stats(&self, vis: &Visibility, filter: &RequestFilter) -> Result<Vec<crate::CacheStats>> {
        let query = format!(
            "SELECT model_group, count(*) AS requests, count(*) FILTER (WHERE cache_hit) AS hits, \
             (count(*) FILTER (WHERE cache_hit))::float8 / count(*)::float8 AS hit_rate, \
             coalesce(sum(saved_tokens), 0)::int8 AS saved_tokens, sum(saved_cost) AS saved_cost \
             FROM request_logs WHERE status = 'success' AND {LOG_VISIBLE} {LOG_MATCHES} \
             GROUP BY 1 ORDER BY requests DESC LIMIT {MODEL_METRICS_LIMIT}"
        );
        let mut tx = self.begin_read().await?;
        let rows = bind_log_filter(sqlx::query_as(&query), vis, filter).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// What each guardrail did to the requests in the window: how often it looked, let through,
    /// blocked, masked, failed or was skipped, and how long it took.
    pub async fn guardrail_stats(
        &self,
        vis: &Visibility,
        filter: &RequestFilter,
    ) -> Result<Vec<crate::GuardrailStats>> {
        let query = format!(
            "SELECT g->>'guardrail' AS guardrail, count(*) AS checks, \
             count(*) FILTER (WHERE g->>'result' = 'allowed') AS allowed, \
             count(*) FILTER (WHERE g->>'result' = 'blocked') AS blocked, \
             count(*) FILTER (WHERE g->>'result' = 'masked') AS masked, \
             count(*) FILTER (WHERE g->>'result' = 'failed') AS failed, \
             count(*) FILTER (WHERE g->>'result' = 'skipped') AS skipped, \
             count(*) FILTER (WHERE (g->>'cached')::boolean) AS cached, \
             avg((g->>'ms')::float8) AS avg_ms, \
             percentile_cont(0.95) WITHIN GROUP (ORDER BY (g->>'ms')::float8) AS p95_ms, \
             max(ended_at) AS last_at \
             FROM request_logs, jsonb_array_elements(coalesce(guardrails, '[]'::jsonb)) AS g \
             WHERE jsonb_typeof(guardrails) = 'array' AND {LOG_VISIBLE} {LOG_MATCHES} \
             GROUP BY 1 ORDER BY checks DESC LIMIT {MODEL_METRICS_LIMIT}"
        );
        let mut tx = self.begin_read().await?;
        let rows = bind_log_filter(sqlx::query_as(&query), vis, filter).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Latency, time to first token, failures and throughput per deployment.
    pub async fn model_metrics(&self, vis: &Visibility, filter: &RequestFilter) -> Result<Vec<ModelMetrics>> {
        const MILLIS: &str = "extract(epoch FROM ended_at - started_at)::float8 * 1000";
        const FIRST: &str = "extract(epoch FROM first_token_at - started_at)::float8 * 1000";
        let query = format!(
            "SELECT model_group, deployment_id, provider, count(*) AS requests, \
             count(*) FILTER (WHERE status = 'error') AS failures, \
             percentile_cont(0.5) WITHIN GROUP (ORDER BY {MILLIS}) FILTER (WHERE status = 'success') AS latency_p50_ms, \
             percentile_cont(0.95) WITHIN GROUP (ORDER BY {MILLIS}) FILTER (WHERE status = 'success') AS latency_p95_ms, \
             percentile_cont(0.99) WITHIN GROUP (ORDER BY {MILLIS}) FILTER (WHERE status = 'success') AS latency_p99_ms, \
             percentile_cont(0.5) WITHIN GROUP (ORDER BY {FIRST}) FILTER (WHERE first_token_at IS NOT NULL) AS first_token_p50_ms, \
             percentile_cont(0.95) WITHIN GROUP (ORDER BY {FIRST}) FILTER (WHERE first_token_at IS NOT NULL) AS first_token_p95_ms, \
             coalesce(sum(prompt_tokens), 0)::int8 AS prompt_tokens, coalesce(sum(completion_tokens), 0)::int8 AS completion_tokens, \
             sum(completion_tokens) FILTER (WHERE status = 'success' AND completion_tokens > 0)::float8 \
                 / nullif(sum({MILLIS}) FILTER (WHERE status = 'success' AND completion_tokens > 0), 0) * 1000 AS tokens_per_second \
             FROM request_logs WHERE NOT cache_hit AND {LOG_VISIBLE} {LOG_MATCHES} \
             GROUP BY 1, 2, 3 ORDER BY requests DESC LIMIT {MODEL_METRICS_LIMIT}"
        );
        let mut tx = self.begin_read().await?;
        let rows = bind_log_filter(sqlx::query_as(&query), vis, filter).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// The slowest requests that took at least this long, slowest first.
    pub async fn slow_requests(
        &self,
        vis: &Visibility,
        filter: &RequestFilter,
        at_least_ms: f64,
        limit: i64,
    ) -> Result<Vec<RequestLog>> {
        let query = format!(
            "SELECT {LOG_FIELDS} FROM request_logs WHERE {LOG_VISIBLE} {LOG_MATCHES} \
             AND ended_at - started_at >= make_interval(secs => $20::float8 / 1000) \
             ORDER BY ended_at - started_at DESC LIMIT $21"
        );
        let mut tx = self.begin_read().await?;
        let rows = bind_log_filter(sqlx::query_as(&query), vis, filter)
            .bind(at_least_ms)
            .bind(limit.clamp(1, 1000))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn get_request(&self, vis: &Visibility, id: Uuid) -> Result<RequestLog> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as(&format!(
            "SELECT {LOG_FIELDS} FROM request_logs WHERE {LOG_VISIBLE} AND request_id = $6 LIMIT 1"
        ))
        .bind(vis.all)
        .bind(&vis.org_ids)
        .bind(&vis.team_ids)
        .bind(&vis.project_ids)
        .bind(vis.user_id)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// A request's stored bodies, for whoever may read them.
    pub async fn get_request_bodies(&self, vis: &Visibility, id: Uuid) -> Result<(Option<Value>, Option<Value>)> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as(&format!(
            "SELECT request_body, response_body FROM request_logs WHERE {LOG_VISIBLE} AND request_id = $6 LIMIT 1"
        ))
        .bind(vis.all)
        .bind(&vis.org_ids)
        .bind(&vis.team_ids)
        .bind(&vis.project_ids)
        .bind(vis.user_id)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row.unwrap_or((None, None)))
    }

    /// What one session did, across every request visible to the caller.
    pub async fn session_summary(&self, vis: &Visibility, session: &str) -> Result<SessionSummary> {
        type Row = (i64, i64, i64, i64, Option<String>, Option<DateTime<Utc>>, Option<DateTime<Utc>>, Vec<String>);
        let mut tx = self.begin_read().await?;
        let row: Row = sqlx::query_as(&format!(
            "SELECT count(*), count(*) FILTER (WHERE status <> 'success'), coalesce(sum(prompt_tokens), 0)::bigint, \
             coalesce(sum(completion_tokens), 0)::bigint, trim_scale(coalesce(sum(cost), 0))::text, min(started_at), max(ended_at), \
             coalesce(array_agg(DISTINCT coalesce(model_group, requested_model)) FILTER (WHERE coalesce(model_group, requested_model) IS NOT NULL), '{{}}') \
             FROM request_logs WHERE {LOG_VISIBLE} AND session_id = $6"
        ))
        .bind(vis.all)
        .bind(&vis.org_ids)
        .bind(&vis.team_ids)
        .bind(&vis.project_ids)
        .bind(vis.user_id)
        .bind(session)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        let (requests, failures, prompt_tokens, completion_tokens, spend, first, last, models) = row;
        let (Some(first_request_at), Some(last_request_at)) = (first, last) else {
            return Err(StoreError::NotFound);
        };
        Ok(SessionSummary {
            session_id: session.to_string(),
            requests,
            failures,
            prompt_tokens,
            completion_tokens,
            spend: spend.unwrap_or_else(|| "0".into()),
            first_request_at,
            last_request_at,
            models,
        })
    }

    // -----------------------------------------------------------------------------------------
    // Tags
    // -----------------------------------------------------------------------------------------

    pub async fn create_tag(
        &self,
        actor: &Actor,
        name: &str,
        description: Option<String>,
        metadata: Value,
        organization_id: Option<Uuid>,
    ) -> Result<Tag> {
        let mut tx = self.begin().await?;
        let out: Tag = sqlx::query_as(
            "INSERT INTO tags (id, name, description, metadata, organization_id, created_by) VALUES ($1, $2, $3, $4, $5, $6) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(name)
        .bind(description)
        .bind(metadata)
        .bind(organization_id)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "tags.create",
            ("tag", out.id.to_string()),
            (organization_id, None),
            None,
            Some(snapshot(&out)),
        )
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn get_tag(&self, id: Uuid) -> Result<Tag> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM tags WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_tags(&self, page: Page) -> Result<Paged<Tag>> {
        let mut tx = self.begin().await?;
        let rows: Vec<Tag> =
            sqlx::query_as("SELECT * FROM tags WHERE ($1::uuid IS NULL OR id > $1) ORDER BY id LIMIT $2")
                .bind(page.after)
                .bind(page.limit + 1)
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |t| t.id))
    }

    pub async fn update_tag(
        &self,
        actor: &Actor,
        id: Uuid,
        description: Option<String>,
        metadata: Option<Value>,
    ) -> Result<Tag> {
        let mut tx = self.begin().await?;
        let before: Tag =
            sqlx::query_as("SELECT * FROM tags WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let after: Tag = sqlx::query_as(
            "UPDATE tags SET description = coalesce($2, description), metadata = coalesce($3, metadata), updated_at = now() \
             WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(description)
        .bind(metadata)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "tags.update",
            ("tag", id.to_string()),
            (after.organization_id, None),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn delete_tag(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: Tag =
            sqlx::query_as("SELECT * FROM tags WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        sqlx::query("DELETE FROM tags WHERE id = $1").bind(id).execute(&mut *tx).await?;
        Self::audit(
            &mut tx,
            actor,
            "tags.delete",
            ("tag", id.to_string()),
            (before.organization_id, None),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Exports
    // -----------------------------------------------------------------------------------------

    /// Files an export, unless its owner has too many running already.
    pub async fn create_export(
        &self,
        kind: &str,
        format: &str,
        query: &Value,
        owner: (Option<Uuid>, Option<Uuid>),
        most_active: i64,
    ) -> Result<Export> {
        let mut tx = self.begin().await?;
        let active: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM exports WHERE status IN ('pending', 'running') \
             AND owner_user IS NOT DISTINCT FROM $1 AND owner_key IS NOT DISTINCT FROM $2",
        )
        .bind(owner.0)
        .bind(owner.1)
        .fetch_one(&mut *tx)
        .await?;
        if active >= most_active {
            return Err(StoreError::Conflict("too many exports are running; wait for one to finish".into()));
        }
        let out = sqlx::query_as(&format!(
            "INSERT INTO exports (id, kind, format, query, owner_user, owner_key) VALUES ($1, $2, $3, $4, $5, $6) RETURNING {EXPORT_FIELDS}"
        ))
        .bind(Uuid::now_v7())
        .bind(kind)
        .bind(format)
        .bind(query)
        .bind(owner.0)
        .bind(owner.1)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn get_export(&self, id: Uuid) -> Result<Export> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(&format!("SELECT {EXPORT_FIELDS} FROM exports WHERE id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn export_result(&self, id: Uuid) -> Result<Vec<u8>> {
        let mut tx = self.begin().await?;
        let out: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT result FROM exports WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        out.ok_or(StoreError::NotFound)
    }

    pub async fn finish_export(&self, id: Uuid, outcome: std::result::Result<(Vec<u8>, i64), String>) -> Result<()> {
        let (status, result, rows, error) = match outcome {
            Ok((bytes, rows)) => ("done", Some(bytes), Some(rows), None),
            Err(error) => ("failed", None, None, Some(error)),
        };
        let mut tx = self.begin().await?;
        sqlx::query(
            "UPDATE exports SET status = $2, result = $3, row_count = $4, error = $5, finished_at = now() WHERE id = $1",
        )
        .bind(id)
        .bind(status)
        .bind(result)
        .bind(rows)
        .bind(error)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Gives up on exports whose instance has gone, and removes old ones.
    pub async fn tidy_exports(&self) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query(&format!(
            "UPDATE exports SET status = 'failed', error = 'the instance running this export stopped', finished_at = now() \
             WHERE status IN ('pending', 'running') AND created_at < now() - interval '{EXPORT_ABANDONED_AFTER}'"
        ))
        .execute(&mut *tx)
        .await?;
        sqlx::query(&format!("DELETE FROM exports WHERE created_at < now() - interval '{EXPORT_KEPT_FOR}'"))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

fn row_is_empty(row: &Value) -> bool {
    row.as_object().is_some_and(|fields| fields.values().all(Value::is_null))
}

/// A value as a spreadsheet will safely read it. A cell starting with one of these is a formula to a
/// spreadsheet, and tags and model names come from whoever makes requests.
pub fn csv_cell(value: &Value) -> String {
    let text = match value {
        Value::Null => return String::new(),
        Value::String(s) => {
            if s.starts_with(['=', '+', '-', '@', '\t', '\r']) {
                format!("'{s}")
            } else {
                s.clone()
            }
        }
        other => other.to_string(),
    };
    if text.contains([',', '"', '\n', '\r']) { format!("\"{}\"", text.replace('"', "\"\"")) } else { text }
}

/// Rows as CSV, with a heading, in the order of `columns`.
pub fn csv_rows(columns: &[String], rows: &[Value], out: &mut String, heading: bool) {
    if heading {
        let cells: Vec<String> = columns.iter().map(|c| csv_cell(&json!(c))).collect();
        out.push_str(&cells.join(","));
        out.push_str("\r\n");
    }
    for row in rows {
        let cells: Vec<String> = columns.iter().map(|c| csv_cell(row.get(c).unwrap_or(&Value::Null))).collect();
        out.push_str(&cells.join(","));
        out.push_str("\r\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spreadsheets_are_not_given_formulas() {
        assert_eq!(csv_cell(&json!("=HYPERLINK(\"x\")")), "\"'=HYPERLINK(\"\"x\"\")\"");
        assert_eq!(csv_cell(&json!("@cmd")), "'@cmd");
        assert_eq!(csv_cell(&json!("+1")), "'+1");
        assert_eq!(csv_cell(&json!("-1")), "'-1");
        assert_eq!(csv_cell(&json!("plain")), "plain");
        assert_eq!(csv_cell(&json!(-1)), "-1", "real numbers stay numbers");
        assert_eq!(csv_cell(&Value::Null), "");
    }

    #[test]
    fn cells_are_quoted_when_they_must_be() {
        assert_eq!(csv_cell(&json!("a,b")), "\"a,b\"");
        assert_eq!(csv_cell(&json!("say \"hi\"")), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_cell(&json!("two\nlines")), "\"two\nlines\"");
    }

    fn query(group_by: &[&str]) -> UsageQuery {
        UsageQuery {
            from: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            to: NaiveDate::from_ymd_opt(2026, 1, 2).unwrap(),
            group_by: group_by.iter().map(|g| g.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_query_reads_one_view() {
        assert_eq!(query(&["day", "team"]).dimension().unwrap(), "global");
        assert_eq!(query(&["tag"]).dimension().unwrap(), "tag");
        assert_eq!(query(&["user", "day"]).dimension().unwrap(), "user");
        assert!(query(&["tag", "customer"]).dimension().is_err(), "their totals overlap");
        let mut filtered = query(&["tag"]);
        filtered.filters.customer = vec!["c".into()];
        assert!(filtered.dimension().is_err());
    }

    #[test]
    fn only_known_columns_reach_the_query() {
        assert!(query(&["day; DROP TABLE tags"]).check().is_err());
        let mut bad = query(&[]);
        bad.metrics = vec!["sum(spend)".into()];
        assert!(bad.check().is_err());
        assert!(query(&["day", "day"]).check().is_err());
        let mut long = query(&[]);
        long.to = long.from + chrono::Duration::days(400);
        assert!(long.check().is_err());
    }
}
