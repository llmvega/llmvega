//! The audit log.

use axum::extract::{Path, Query};
use chrono::{DateTime, Utc};
use lv_store::AuditFilter;
use serde::Deserialize;
use serde_json::json;

use super::{ApiResult, Principal, Problem, ok};

#[derive(Debug, Deserialize)]
pub(crate) struct AuditQuery {
    object_type: Option<String>,
    object_id: Option<String>,
    actor_id: Option<String>,
    /// An action, or the start of some: `keys` covers `keys.create` and `keys.rotate`.
    action: Option<String>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    before_id: Option<i64>,
    limit: Option<i64>,
}

pub(crate) async fn list_audit(p: Principal, Query(q): Query<AuditQuery>) -> ApiResult {
    if let (Some(from), Some(to)) = (q.from, q.to)
        && to < from
    {
        return Err(Problem::invalid("`to` is before `from`"));
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let f = AuditFilter {
        object_type: q.object_type,
        object_id: q.object_id,
        actor_id: q.actor_id,
        action: q.action.filter(|a| !a.is_empty()),
        from: q.from,
        to: q.to,
        before_id: q.before_id,
        limit,
    };
    let data = p.db()?.list_audit(&p.visibility("audit:read"), &f).await?;
    let next = if data.len() as i64 == limit { data.last().map(|e| e.id) } else { None };
    ok(json!({"data": data, "next_before_id": next, "has_more": next.is_some()}))
}

pub(crate) async fn get_audit(p: Principal, Path(id): Path<i64>) -> ApiResult {
    let entry = p.db()?.get_audit(id).await?;
    let vis = p.visibility("audit:read");
    let visible = vis.all
        || entry.organization_id.is_some_and(|o| vis.org_ids.contains(&o))
        || entry.team_id.is_some_and(|t| vis.team_ids.contains(&t));
    if !visible {
        return Err(Problem::not_found());
    }
    ok(entry)
}
