//! Rate limits on what callers may do. Setting one takes authority over its subject, as with budgets.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use lv_store::{RateLimit, RateLimitValues, Store};
use schemars::JsonSchema;
use serde::Deserialize;
use uuid::Uuid;

use super::{
    ApiResult, PageQuery, Principal, Problem, Res, audit_scope,
    budgets::{EntityQuery, authority},
    created_tagged, no_content, paged, tagged,
};
use crate::AppState;

type St = State<Arc<AppState>>;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LimitBody {
    /// `key`, `user`, `team`, `team_member`, `project`, `organization`, `organization_member`, `customer` or `tag`.
    entity_type: String,
    /// As for budgets.
    entity_id: String,
    /// For a customer: the organization that names it.
    organization_id: Option<Uuid>,
    /// Limits only this model; may end in `*`.
    model: Option<String>,
    #[serde(flatten)]
    values: LimitValues,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct LimitValues {
    rpm: Option<i64>,
    tpm: Option<i64>,
    tpd: Option<i64>,
    max_parallel: Option<i32>,
    /// Requests one session may make, to stop an agent going round in circles.
    max_session_requests: Option<i64>,
    /// `guaranteed` refuses at the limit. `best_effort` goes past it while the model has room.
    /// `dynamic` shares a busy model's capacity among those using it, by `priority_weight`.
    limit_type: Option<String>,
    priority_weight: Option<i32>,
}

impl LimitValues {
    fn checked(self) -> Result<RateLimitValues, Problem> {
        for (name, value) in [
            ("rpm", self.rpm),
            ("tpm", self.tpm),
            ("tpd", self.tpd),
            ("max_parallel", self.max_parallel.map(i64::from)),
            ("max_session_requests", self.max_session_requests),
            ("priority_weight", self.priority_weight.map(i64::from)),
        ] {
            if value.is_some_and(|v| v <= 0) {
                return Err(Problem::invalid(format!("`{name}` must be positive")));
            }
        }
        let limit_type = self.limit_type.unwrap_or_else(|| "guaranteed".into());
        if !["guaranteed", "best_effort", "dynamic"].contains(&limit_type.as_str()) {
            return Err(Problem::invalid("`limit_type` is guaranteed, best_effort or dynamic"));
        }
        let nothing = self.rpm.is_none()
            && self.tpm.is_none()
            && self.tpd.is_none()
            && self.max_parallel.is_none()
            && self.max_session_requests.is_none();
        if nothing && limit_type != "dynamic" {
            return Err(Problem::invalid(
                "name at least one of `rpm`, `tpm`, `tpd`, `max_parallel` and `max_session_requests`",
            ));
        }
        Ok(RateLimitValues {
            rpm: self.rpm,
            tpm: self.tpm,
            tpd: self.tpd,
            max_parallel: self.max_parallel,
            max_session_requests: self.max_session_requests,
            limit_type,
            priority_weight: self.priority_weight.unwrap_or(1),
        })
    }
}

fn clear(st: &AppState) {
    if let Some(limits) = &st.rate_limits {
        limits.clear();
    }
    // A limit on an access group adds it to those requests are matched against.
    if let Some(budgets) = &st.budgets {
        budgets.clear();
    }
}

pub(crate) async fn create(State(st): St, p: Principal, Json(b): Json<LimitBody>) -> ApiResult {
    let s = p.db()?;
    if b.entity_type == "provider" || b.entity_type == "deployment" {
        return Err(Problem::invalid("rate limits do not apply here: set `rpm` and `tpm` on the deployments"));
    }
    if b.organization_id.is_some() && b.entity_type != "customer" {
        return Err(Problem::invalid("`organization_id` applies to customers only"));
    }
    let (res, entity_id) = authority(s, &st, &b.entity_type, &b.entity_id, b.organization_id).await?;
    p.require("rate_limits:write", "rate_limits:read", res)?;
    let model = b.model.unwrap_or_default();
    if model.starts_with("group:") {
        return Err(Problem::invalid(
            "a rate limit's `model` is a model name or pattern; access groups are not supported here yet",
        ));
    }
    let row = s
        .create_rate_limit(&p.actor(), (&b.entity_type, &entity_id), &model, &b.values.checked()?, audit_scope(res))
        .await?;
    clear(&st);
    created_tagged(&row)
}

/// What rate limits can be on.
const KINDS: &[&str] = &[
    "key",
    "user",
    "team",
    "team_member",
    "project",
    "organization",
    "organization_member",
    "customer",
    "tag",
    "access_group",
];

/// Only the limits on one kind of entity.
#[derive(serde::Deserialize)]
pub(crate) struct KindQuery {
    kind: Option<String>,
}

pub(crate) async fn list(
    p: Principal,
    Query(e): Query<EntityQuery>,
    Query(k): Query<KindQuery>,
    Query(q): Query<PageQuery>,
) -> ApiResult {
    if !p.key_allows("rate_limits:read") {
        return Err(Problem::forbidden("read rate limits with this key"));
    }
    let s = p.db()?;
    let entity = e.stored()?;
    let kind = k.kind.filter(|t| !t.is_empty());
    if kind.as_deref().is_some_and(|t| !KINDS.contains(&t)) {
        return Err(Problem::invalid(
            "`kind` is one of key, user, team, team_member, project, organization, organization_member, customer, tag or access_group",
        ));
    }
    let page =
        s.list_rate_limits(entity.as_ref().map(|(k, i)| (k.as_str(), i.as_str())), kind.as_deref(), q.page()).await?;
    let data = page.data.into_iter().filter(|row| p.has("rate_limits:read", place(row))).collect();
    paged(lv_store::Paged { data, next_cursor: page.next_cursor })
}

fn place(row: &RateLimit) -> Res {
    match (row.team_id, row.organization_id) {
        (Some(team), org) => Res::Team { org, team },
        (None, Some(org)) => Res::Org(org),
        (None, None) => Res::Instance,
    }
}

async fn load(s: &Store, p: &Principal, id: Uuid) -> Result<RateLimit, Problem> {
    let row = s.get_rate_limit(id).await?;
    if !p.has("rate_limits:read", place(&row)) {
        return Err(Problem::not_found());
    }
    Ok(row)
}

pub(crate) async fn get(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    p.read(&load(p.db()?, &p, id).await?)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct UsageQuery {
    /// A session to read requests per session for.
    session_id: Option<String>,
}

/// How much of a limit is in use now, read without counting.
pub(crate) async fn usage(State(st): St, p: Principal, Path(id): Path<Uuid>, Query(q): Query<UsageQuery>) -> ApiResult {
    let row = load(p.db()?, &p, id).await?;
    let session = q.session_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if session.is_some_and(|s| s.len() > 512) {
        return Err(Problem::invalid("session_id is longer than 512 characters"));
    }
    let unavailable = |detail: &str| Problem::new(StatusCode::SERVICE_UNAVAILABLE, "limits_unavailable", detail);
    let Some(engine) = &st.rate_limits else {
        return Err(unavailable("rate limits are not enforced on this gateway"));
    };
    let used = engine.usage(&row, session).await.map_err(|e| unavailable(&e.message))?;
    super::ok(serde_json::json!(used))
}

/// Replaces its values: anything not named stops being limited.
pub(crate) async fn update(State(st): St, p: Principal, Path(id): Path<Uuid>, Json(b): Json<LimitValues>) -> ApiResult {
    let s = p.db()?;
    let row = load(s, &p, id).await?;
    p.require("rate_limits:write", "rate_limits:read", place(&row))?;
    let updated = s.update_rate_limit(&p.actor(), id, &b.checked()?).await?;
    clear(&st);
    tagged(&updated)
}

pub(crate) async fn delete(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let row = load(s, &p, id).await?;
    p.require("rate_limits:write", "rate_limits:read", place(&row))?;
    s.delete_rate_limit(&p.actor(), id).await?;
    clear(&st);
    no_content()
}
