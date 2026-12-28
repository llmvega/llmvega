//! Reading back what requests did: totals, the request log, sessions, tags and exports. People see
//! what their roles cover, and always their own.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::header,
    response::IntoResponse,
};
use chrono::{DateTime, TimeZone, Utc};
use lv_store::{RequestCursor, RequestFilter, RequestLog, Store, Tag, UsageQuery, Visibility, csv_rows};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    ApiResult, PageQuery, Principal, Problem, Res, audit_scope, created, created_tagged, no_content, ok, paged, tagged,
    valid_name,
};
use crate::AppState;

type St = State<Arc<AppState>>;

/// How many exports one owner may have running.
const MOST_ACTIVE_EXPORTS: i64 = 3;
/// Rows read from the request log at a time, while exporting.
const EXPORT_PAGE: i64 = 1000;

pub(crate) async fn query_usage(p: Principal, Json(q): Json<UsageQuery>) -> ApiResult {
    ok(p.db()?.query_usage(&p.visibility("usage:read"), &q).await?)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct RequestsQuery {
    limit: Option<i64>,
    cursor: Option<String>,
    /// Text in the stored request or response, ignoring case. Needs `from`, at most 31 days back.
    body_contains: Option<String>,
    #[serde(flatten)]
    filter: RequestFilter,
}

fn cursor_text(cursor: RequestCursor) -> String {
    format!("{}_{}", cursor.0.timestamp_micros(), cursor.1)
}

fn parse_cursor(text: &str) -> Result<RequestCursor, Problem> {
    let bad = || Problem::invalid("`cursor` is not one this API gave out");
    let (micros, id) = text.split_once('_').ok_or_else(bad)?;
    let micros: i64 = micros.parse().map_err(|_| bad())?;
    let at: DateTime<Utc> = Utc.timestamp_micros(micros).single().ok_or_else(bad)?;
    Ok((at, id.parse().map_err(|_| bad())?))
}

pub(crate) async fn list_requests(p: Principal, Query(q): Query<RequestsQuery>) -> ApiResult {
    let cursor = q.cursor.as_deref().map(parse_cursor).transpose()?;
    let vis = p.visibility("requests:read");
    let text = q.body_contains.as_deref().map(str::trim).filter(|t| !t.is_empty());
    if let Some(text) = text {
        if text.chars().count() < 3 {
            return Err(Problem::invalid("`body_contains` needs at least 3 characters"));
        }
        let from = q.filter.from.ok_or_else(|| Problem::invalid("searching bodies needs `from`"))?;
        let to = q.filter.to.unwrap_or_else(Utc::now);
        if (to - from).num_days() >= LONGEST_REPORT_DAYS {
            return Err(Problem::invalid(format!("searching bodies covers at most {LONGEST_REPORT_DAYS} days")));
        }
    }
    let readable = p.visibility("requests.bodies:read");
    let body = text.map(|t| (t, &readable));
    let limit = q.limit.unwrap_or(50).min(200);
    let (rows, next) = p.db()?.search_requests(&vis, &q.filter, body, cursor, limit).await?;
    let next_cursor = next.map(cursor_text);
    ok(json!({"data": rows, "has_more": next_cursor.is_some(), "next_cursor": next_cursor}))
}

/// Whose requests to erase: at least one of the key, person, organization or end user, and
/// optionally only between two times.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ErasureBody {
    key_id: Option<Uuid>,
    user_id: Option<Uuid>,
    organization_id: Option<Uuid>,
    /// The caller's own customer, as sent in `user` or `x-llmvega-end-user`.
    end_user: Option<String>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
}

/// Erases requests, with what was said in them, among those the caller may delete. Cannot be undone.
pub(crate) async fn erase_requests(p: Principal, Json(b): Json<ErasureBody>) -> ApiResult {
    let end_user = b.end_user.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(String::from);
    if b.key_id.is_none() && b.user_id.is_none() && b.organization_id.is_none() && end_user.is_none() {
        return Err(Problem::invalid(
            "name whose requests to erase: `key_id`, `user_id`, `organization_id` or `end_user`",
        ));
    }
    if end_user.as_ref().is_some_and(|v| v.len() > 512) {
        return Err(Problem::invalid("`end_user` is longer than 512 characters"));
    }
    if let (Some(from), Some(to)) = (b.from, b.to)
        && from >= to
    {
        return Err(Problem::invalid("`from` must be before `to`"));
    }
    // Only what a grant reaches: people do not erase their own requests without one.
    let vis = Visibility { user_id: None, ..p.visibility("requests:delete") };
    if !vis.all && vis.org_ids.is_empty() && vis.team_ids.is_empty() && vis.project_ids.is_empty() {
        return Err(Problem::forbidden("erase requests"));
    }
    let filter = RequestFilter {
        from: b.from,
        to: b.to,
        key_id: b.key_id,
        user_id: b.user_id,
        organization_id: b.organization_id,
        end_user,
        ..Default::default()
    };
    ok(p.db()?.erase_requests(&p.actor(), &vis, &filter).await?)
}

/// Whether this caller may read what was said in this request, which takes more than seeing that it happened.
fn may_read_bodies(p: &Principal, vis: &Visibility, row: &RequestLog) -> bool {
    vis.all
        || row.organization_id.is_some_and(|o| vis.org_ids.contains(&o))
        || row.team_id.is_some_and(|t| vis.team_ids.contains(&t))
        || row.project_id.is_some_and(|i| vis.project_ids.contains(&i))
        || (p.key_allows("requests.bodies:read") && row.user_id.is_some() && row.user_id == p.user_id())
}

pub(crate) async fn get_request(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let row = s.get_request(&p.visibility("requests:read"), id).await?;
    let mut out = serde_json::to_value(&row).unwrap_or(Value::Null);
    let vis = p.visibility("requests.bodies:read");
    if may_read_bodies(&p, &vis, &row) {
        let (request, response) = s.get_request_bodies(&vis, id).await?;
        out["request_body"] = request.unwrap_or(Value::Null);
        out["response_body"] = response.unwrap_or(Value::Null);
    }
    ok(out)
}

/// The longest a report reads at once, since it reads every row of the log in that time.
const LONGEST_REPORT_DAYS: i64 = 31;

/// A report's time, by default the last day, and refused if too long to read.
fn report_window(filter: &mut RequestFilter) -> Result<(), Problem> {
    let to = filter.to.unwrap_or_else(Utc::now);
    let from = filter.from.unwrap_or(to - chrono::Duration::days(1));
    if to - from > chrono::Duration::days(LONGEST_REPORT_DAYS) {
        return Err(Problem::invalid(format!("reports cover at most {LONGEST_REPORT_DAYS} days at a time")));
    }
    filter.from = Some(from);
    filter.to = Some(to);
    Ok(())
}

/// How requests have been failing, by day and by how.
pub(crate) async fn list_errors(p: Principal, Query(mut filter): Query<RequestFilter>) -> ApiResult {
    report_window(&mut filter)?;
    let rows = p.db()?.error_summary(&p.visibility("requests:read"), &filter).await?;
    ok(json!({"data": rows, "from": filter.from, "to": filter.to}))
}

/// What the response cache has done. As for the other reports, the last day by default.
pub(crate) async fn cache_metrics(p: Principal, Query(mut filter): Query<RequestFilter>) -> ApiResult {
    report_window(&mut filter)?;
    let rows = p.db()?.cache_stats(&p.visibility("requests:read"), &filter).await?;
    ok(json!({"data": rows, "from": filter.from, "to": filter.to}))
}

/// What each guardrail did: how often it looked, blocked, masked, failed or was skipped, and how
/// long it took.
pub(crate) async fn guardrail_metrics(p: Principal, Query(mut filter): Query<RequestFilter>) -> ApiResult {
    report_window(&mut filter)?;
    let rows = p.db()?.guardrail_stats(&p.visibility("requests:read"), &filter).await?;
    ok(json!({"data": rows, "from": filter.from, "to": filter.to}))
}

/// How each deployment has been doing.
pub(crate) async fn model_metrics(p: Principal, Query(mut filter): Query<RequestFilter>) -> ApiResult {
    report_window(&mut filter)?;
    let rows = p.db()?.model_metrics(&p.visibility("requests:read"), &filter).await?;
    ok(json!({"data": rows, "from": filter.from, "to": filter.to}))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SlowQuery {
    /// Only requests that took at least this long.
    at_least_ms: Option<f64>,
    limit: Option<i64>,
    #[serde(flatten)]
    filter: RequestFilter,
}

/// The slowest requests.
pub(crate) async fn slow_requests(p: Principal, Query(mut q): Query<SlowQuery>) -> ApiResult {
    report_window(&mut q.filter)?;
    let vis = p.visibility("requests:read");
    let rows = p.db()?.slow_requests(&vis, &q.filter, q.at_least_ms.unwrap_or(0.0), q.limit.unwrap_or(50)).await?;
    ok(json!({"data": rows, "from": q.filter.from, "to": q.filter.to}))
}

pub(crate) async fn get_session(p: Principal, Path(id): Path<String>) -> ApiResult {
    ok(p.db()?.session_summary(&p.visibility("requests:read"), &id).await?)
}

// ---------------------------------------------------------------------------------------------
// Tags
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TagBody {
    name: String,
    description: Option<String>,
    metadata: Option<Value>,
    /// Which organization it belongs to. None makes it shared, which only an instance admin may do.
    organization_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TagPatch {
    description: Option<String>,
    metadata: Option<Value>,
}

fn tag_res(organization_id: Option<Uuid>) -> Res {
    organization_id.map(Res::Org).unwrap_or(Res::Instance)
}

pub(crate) async fn create_tag(p: Principal, Json(b): Json<TagBody>) -> ApiResult {
    let res = tag_res(b.organization_id);
    p.require("tags:write", "tags:read", res)?;
    let name = valid_name(&b.name)?;
    let tag = p
        .db()?
        .create_tag(&p.actor(), &name, b.description, b.metadata.unwrap_or_else(|| json!({})), audit_scope(res).0)
        .await?;
    created_tagged(&tag)
}

pub(crate) async fn list_tags(p: Principal, Query(q): Query<PageQuery>) -> ApiResult {
    if !p.key_allows("tags:read") {
        return Err(Problem::forbidden("read tags with this key"));
    }
    let page = p.db()?.list_tags(q.page()).await?;
    let data = page.data.into_iter().filter(|t| readable(&p, t)).collect();
    paged(lv_store::Paged { data, next_cursor: page.next_cursor })
}

/// Shared tags are for anyone who may read tags at all.
fn readable(p: &Principal, tag: &Tag) -> bool {
    match tag.organization_id {
        Some(org) => p.has("tags:read", Res::Org(org)),
        None => p.is_root() || p.grants().iter().any(|g| g.permissions.iter().any(|x| x == "*" || x == "tags:read")),
    }
}

async fn load_tag(s: &Store, p: &Principal, id: Uuid) -> Result<Tag, Problem> {
    let tag = s.get_tag(id).await?;
    if !readable(p, &tag) {
        return Err(Problem::not_found());
    }
    Ok(tag)
}

/// A tag and what has been spent under it, as far as the caller can see.
pub(crate) async fn get_tag(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let tag = load_tag(s, &p, id).await?;
    let today = Utc::now().date_naive();
    let query = UsageQuery {
        from: today - chrono::Duration::days(30),
        to: today,
        metrics: vec!["spend".into(), "requests".into()],
        filters: lv_store::UsageFilters { tag: vec![tag.name.clone()], ..Default::default() },
        ..Default::default()
    };
    let usage = s.query_usage(&p.visibility("usage:read"), &query).await?;
    let mut out = serde_json::to_value(&tag).unwrap_or(Value::Null);
    let totals = usage.data.first();
    out["last_30_days"] = json!({
        "spend": totals.and_then(|t| t.get("spend")).cloned().unwrap_or(json!("0")),
        "requests": totals.and_then(|t| t.get("requests")).cloned().unwrap_or(json!(0)),
    });
    ok(out)
}

pub(crate) async fn update_tag(p: Principal, Path(id): Path<Uuid>, Json(b): Json<TagPatch>) -> ApiResult {
    let s = p.db()?;
    let tag = load_tag(s, &p, id).await?;
    p.require("tags:write", "tags:read", tag_res(tag.organization_id))?;
    tagged(&s.update_tag(&p.actor(), id, b.description, b.metadata).await?)
}

/// Removes the name from the registry. What was recorded under it stays.
pub(crate) async fn delete_tag(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let tag = load_tag(s, &p, id).await?;
    p.require("tags:write", "tags:read", tag_res(tag.organization_id))?;
    s.delete_tag(&p.actor(), id).await?;
    no_content()
}

// ---------------------------------------------------------------------------------------------
// Exports
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExportBody {
    /// `usage`, with a query as for `/admin/v1/usage:query`; `requests`, with request log filters; or
    /// `focus`, costs in the FinOps FOCUS 1.4 format, with `{"from": "YYYY-MM-DD", "to": "YYYY-MM-DD"}`.
    /// Stored bodies are never exported.
    kind: String,
    /// `csv` or `json`; `csv` only for `focus`.
    format: String,
    query: Value,
}

#[derive(Clone)]
enum ExportQuery {
    Usage(UsageQuery),
    Requests(RequestFilter),
    /// Days, both included, and each deployment's upstream model.
    Focus(chrono::NaiveDate, chrono::NaiveDate, std::sync::Arc<std::collections::HashMap<String, String>>),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FocusQuery {
    from: chrono::NaiveDate,
    to: chrono::NaiveDate,
}

const REQUEST_COLUMNS: [&str; 24] = [
    "request_id",
    "started_at",
    "ended_at",
    "call_type",
    "status",
    "http_status",
    "error_code",
    "api_key_id",
    "user_id",
    "team_id",
    "project_id",
    "organization_id",
    "end_user",
    "requested_model",
    "model_group",
    "deployment_id",
    "provider",
    "upstream_model",
    "prompt_tokens",
    "completion_tokens",
    "usage_estimated",
    "cost",
    "session_id",
    "client_ip",
];

pub(crate) async fn create_export(State(st): St, p: Principal, Json(b): Json<ExportBody>) -> ApiResult {
    if b.format != "csv" && b.format != "json" {
        return Err(Problem::invalid("`format` is csv or json"));
    }
    let bad = |e: serde_json::Error| Problem::invalid(format!("`query`: {e}"));
    let (query, vis) = match b.kind.as_str() {
        "usage" => {
            (ExportQuery::Usage(serde_json::from_value(b.query.clone()).map_err(bad)?), p.visibility("usage:read"))
        }
        "requests" => (
            ExportQuery::Requests(serde_json::from_value(b.query.clone()).map_err(bad)?),
            p.visibility("requests:read"),
        ),
        "focus" => {
            if b.format != "csv" {
                return Err(Problem::invalid("a `focus` export is csv"));
            }
            let q: FocusQuery = serde_json::from_value(b.query.clone()).map_err(bad)?;
            if q.to < q.from {
                return Err(Problem::invalid("`to` is before `from`"));
            }
            if (q.to - q.from).num_days() >= LONGEST_REPORT_DAYS {
                return Err(Problem::invalid(format!("a FOCUS export covers at most {LONGEST_REPORT_DAYS} days")));
            }
            let models = std::sync::Arc::new(crate::focus::models_of(&st).await);
            (ExportQuery::Focus(q.from, q.to, models), p.visibility("usage:read"))
        }
        _ => return Err(Problem::invalid("`kind` is usage, requests or focus")),
    };
    let s = p.db()?.clone();
    // An invalid query should fail now rather than become a failed export.
    if let ExportQuery::Usage(usage) = &query {
        usage.check()?;
    }
    let owner_key = if p.user_id().is_none() { p.key_id() } else { None };
    let export = s.create_export(&b.kind, &b.format, &b.query, (p.user_id(), owner_key), MOST_ACTIVE_EXPORTS).await?;
    let (id, format) = (export.id, b.format);
    let most = st.export_max_bytes;
    tokio::spawn(async move {
        let outcome = run_export(&s, &vis, &query, &format, most).await;
        if let Err(e) = &outcome {
            tracing::warn!(export = %id, error = %e, "an export failed");
        }
        if let Err(e) = s.finish_export(id, outcome).await {
            tracing::error!(export = %id, error = %e, "cannot record how an export ended");
        }
    });
    created(export)
}

async fn run_export(
    s: &Store,
    vis: &Visibility,
    query: &ExportQuery,
    format: &str,
    most_bytes: usize,
) -> Result<(Vec<u8>, i64), String> {
    let failed = |e: lv_store::StoreError| {
        tracing::warn!(error = %e, "cannot read what is being exported");
        "cannot read the data; try again".to_string()
    };
    let too_big = || format!("the export is larger than the {most_bytes} bytes allowed; narrow it");
    let mut out = String::new();
    let mut rows = 0_i64;
    let csv = format == "csv";
    match query {
        ExportQuery::Usage(usage) => {
            let report = s.query_usage(vis, usage).await.map_err(failed)?;
            if report.truncated {
                return Err(format!("more than {} rows match; narrow it", lv_store::USAGE_ROW_LIMIT));
            }
            rows = report.data.len() as i64;
            if csv {
                csv_rows(&usage.columns(), &report.data, &mut out, true);
            } else {
                out = Value::Array(report.data).to_string();
            }
        }
        ExportQuery::Requests(filter) => {
            let columns: Vec<String> = REQUEST_COLUMNS.iter().map(|c| c.to_string()).collect();
            let mut cursor = None;
            if !csv {
                out.push('[');
            }
            loop {
                let (page, next) = s.list_requests(vis, filter, cursor, EXPORT_PAGE).await.map_err(failed)?;
                let values: Vec<Value> = page.iter().map(|r| serde_json::to_value(r).unwrap_or(Value::Null)).collect();
                if csv {
                    csv_rows(&columns, &values, &mut out, rows == 0);
                } else {
                    for value in &values {
                        if rows > 0 {
                            out.push(',');
                        }
                        out.push_str(&value.to_string());
                        rows += 1;
                    }
                }
                if csv {
                    rows += values.len() as i64;
                }
                if out.len() > most_bytes {
                    return Err(too_big());
                }
                match next {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
            if !csv {
                out.push(']');
            }
        }
        ExportQuery::Focus(from, to, models) => {
            let (found, more) = s.focus_rows(vis, *from, *to, crate::focus::MOST_ROWS).await.map_err(failed)?;
            if more {
                return Err(format!("more than {} rows match; narrow it", crate::focus::MOST_ROWS));
            }
            rows = found.len() as i64;
            out = crate::focus::csv(&found, models);
        }
    }
    if out.len() > most_bytes {
        return Err(too_big());
    }
    Ok((out.into_bytes(), rows))
}

pub(crate) async fn get_export(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    ok(p.db()?.get_export(id).await?)
}

pub(crate) async fn download_export(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let export = s.get_export(id).await?;
    match export.status.as_str() {
        "done" => {}
        "failed" => return Err(Problem::invalid(export.error.unwrap_or_else(|| "this export failed".into()))),
        _ => {
            return Err(Problem::new(axum::http::StatusCode::CONFLICT, "conflict", "this export has not finished"));
        }
    }
    let bytes = s.export_result(id).await?;
    let (content_type, extension) =
        if export.format == "csv" { ("text/csv; charset=utf-8", "csv") } else { ("application/json", "json") };
    let disposition = format!("attachment; filename=\"llmvega-{}-{id}.{extension}\"", export.kind);
    Ok(([(header::CONTENT_TYPE, content_type.to_string()), (header::CONTENT_DISPOSITION, disposition)], bytes)
        .into_response())
}
