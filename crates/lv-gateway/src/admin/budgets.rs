//! Budgets and what they apply to.
//!
//! Applying a budget is an act of authority over what it limits, so it needs permission one level up:
//! a team cannot lift its own limit, as with its model ceiling. Keys are the exception, because their
//! parent is the team that holds them.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use lv_pricing::parse_price;
use lv_store::{
    Budget, BudgetAssignment, BudgetPatch, NewBudget, Store, customer_entity, next_reset, parse_budget_period,
};
use rust_decimal::Decimal;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer};
use uuid::Uuid;

use super::{
    ApiResult, PageQuery, Principal, Problem, Res, audit_scope, created, created_tagged, keys, no_content, ok, paged,
    parse_duration, tagged, valid_name,
};
use crate::AppState;

type St = State<Arc<AppState>>;

fn money(field: &str, text: &str) -> Result<Decimal, Problem> {
    parse_price(text)
        .ok_or_else(|| Problem::invalid(format!("`{field}` must be a non-negative decimal string, such as \"10.50\"")))
}

pub(crate) fn double_option<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BudgetBody {
    name: String,
    /// Instance-wide if omitted; otherwise usable only within this organization.
    organization_id: Option<Uuid>,
    /// In dollars, as a decimal string. Without one, spend is tracked and alerted on but never refused.
    max_budget: Option<String>,
    /// Alerts when crossed, and blocks nothing.
    soft_budget: Option<String>,
    /// `12h`, `1d`, `7d`, `2w`, `1mo` or `1y`. Without one, it never resets.
    duration: Option<String>,
    /// An IANA name such as `Europe/Paris`, whose midnight and month start windows follow.
    timezone: Option<String>,
    /// Applies to each session on its own (`metadata.session_id` or `x-llmvega-session-id`).
    #[serde(default)]
    per_session: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BudgetPatchBody {
    name: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    max_budget: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    soft_budget: Option<Option<String>>,
    /// Added to the limit until `temp_increase_expires_in` runs out. `null` removes it.
    #[serde(default, deserialize_with = "double_option")]
    temp_increase: Option<Option<String>>,
    /// Such as `7d`.
    temp_increase_expires_in: Option<String>,
}

fn timezone_of(budget: &Budget) -> Tz {
    budget.timezone.parse().unwrap_or(Tz::UTC)
}

fn first_reset(budget: &Budget, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let period = parse_budget_period(budget.duration.as_deref()?)?;
    Some(next_reset(now, period, timezone_of(budget)))
}

fn budget_res(org: Option<Uuid>) -> Res {
    org.map(Res::Org).unwrap_or(Res::Instance)
}

fn clear(st: &AppState) {
    st.auth_cache.clear();
    if let Some(budgets) = &st.budgets {
        budgets.clear();
    }
}

pub(crate) async fn create_budget(p: Principal, Json(b): Json<BudgetBody>) -> ApiResult {
    let s = p.db()?;
    p.require("budgets:write", "budgets:read", budget_res(b.organization_id))?;
    if let Some(org) = b.organization_id {
        s.get_org(org).await?;
    }
    if let Some(duration) = &b.duration
        && parse_budget_period(duration).is_none()
    {
        return Err(Problem::invalid("`duration` is a number and a unit: h, d, w, mo or y, as in `1mo`"));
    }
    let timezone = b.timezone.unwrap_or_else(|| "UTC".into());
    if timezone.parse::<Tz>().is_err() {
        return Err(Problem::invalid("`timezone` must be an IANA name such as `Europe/Paris`"));
    }
    let row = NewBudget {
        organization_id: b.organization_id,
        name: valid_name(&b.name)?,
        max_budget: b.max_budget.as_deref().map(|v| money("max_budget", v)).transpose()?,
        soft_budget: b.soft_budget.as_deref().map(|v| money("soft_budget", v)).transpose()?,
        duration: b.duration,
        timezone,
        temp_increase: None,
        temp_increase_expires_at: None,
        per_session: b.per_session,
    };
    created_tagged(&s.create_budget(&p.actor(), row).await?)
}

pub(crate) async fn list_budgets(p: Principal, Query(q): Query<PageQuery>) -> ApiResult {
    let s = p.db()?;
    if !p.key_allows("budgets:read") {
        return Err(Problem::forbidden("read budgets with this key"));
    }
    // Row-level security limits this to the instance's budgets and those of organizations the
    // caller is inside: people should be able to see what limits them.
    paged(s.list_budgets(q.page()).await?)
}

/// Row-level security decides which budgets can be seen at all: see `list_budgets`.
async fn load(s: &Store, p: &Principal, id: Uuid) -> Result<Budget, Problem> {
    if !p.key_allows("budgets:read") && !p.key_allows("budgets:write") {
        return Err(Problem::not_found());
    }
    Ok(s.get_budget(id).await?)
}

pub(crate) async fn get_budget(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    p.read(&load(p.db()?, &p, id).await?)
}

pub(crate) async fn update_budget(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    Json(b): Json<BudgetPatchBody>,
) -> ApiResult {
    let s = p.db()?;
    let budget = load(s, &p, id).await?;
    p.require("budgets:write", "budgets:read", budget_res(budget.organization_id))?;
    let optional = |field: &str, value: &Option<Option<String>>| -> Result<Option<Option<Decimal>>, Problem> {
        match value {
            None => Ok(None),
            Some(None) => Ok(Some(None)),
            Some(Some(text)) => money(field, text).map(|d| Some(Some(d))),
        }
    };
    let expires = b
        .temp_increase_expires_in
        .as_deref()
        .map(|text| parse_duration(text, "temp_increase_expires_in"))
        .transpose()?
        .map(|secs| Utc::now() + Duration::seconds(secs));
    if matches!(b.temp_increase, Some(Some(_))) && expires.is_none() {
        // One forgotten about would quietly raise the limit for good.
        return Err(Problem::invalid("`temp_increase` needs `temp_increase_expires_in`"));
    }
    let patch = BudgetPatch {
        name: b.name.as_deref().map(valid_name).transpose()?,
        max_budget: optional("max_budget", &b.max_budget)?,
        soft_budget: optional("soft_budget", &b.soft_budget)?,
        temp_increase: optional("temp_increase", &b.temp_increase)?,
        temp_increase_expires_at: match &b.temp_increase {
            Some(None) => Some(None),
            _ => expires.map(Some),
        },
    };
    let updated = s.update_budget(&p.actor(), id, patch).await?;
    clear(&st);
    tagged(&updated)
}

pub(crate) async fn delete_budget(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let budget = load(s, &p, id).await?;
    p.require("budgets:write", "budgets:read", budget_res(budget.organization_id))?;
    s.delete_budget(&p.actor(), id).await?;
    no_content()
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssignBody {
    /// `key`, `user`, `team`, `team_member`, `project`, `organization`, `organization_member`,
    /// `customer`, `tag` or `provider`.
    entity_type: String,
    /// An id; `<team>:<user>` or `<organization>:<user>` for members; the name for a tag or provider.
    /// For a customer, its id as named on requests, with `organization_id`.
    entity_id: String,
    /// For a customer: the organization that names it.
    organization_id: Option<Uuid>,
    /// Limits only this model; may end in `*`.
    model: Option<String>,
    /// Sends requests here instead of refusing them, once this budget is used up.
    fallback_model: Option<String>,
}

fn ids(pair: &str) -> Result<(Uuid, Uuid), Problem> {
    let bad = || Problem::invalid("a member is named `<scope id>:<user id>`");
    let (scope, user) = pair.split_once(':').ok_or_else(bad)?;
    Ok((scope.parse().map_err(|_| bad())?, user.parse().map_err(|_| bad())?))
}

/// Where permission is needed to limit this, and which tenant its row belongs to.
pub(crate) async fn authority(
    s: &Store,
    st: &AppState,
    entity_type: &str,
    entity_id: &str,
    organization_id: Option<Uuid>,
) -> Result<(Res, String), Problem> {
    let not_id = || Problem::invalid("`entity_id` is not an id");
    let team_parent = |org: Option<Uuid>| org.map(Res::Org).unwrap_or(Res::Instance);
    Ok(match entity_type {
        "key" => {
            let id: Uuid = entity_id.parse().map_err(|_| not_id())?;
            let key = s.get_key(id).await?;
            (keys::key_res(&key), entity_id.to_string())
        }
        "user" => {
            let id: Uuid = entity_id.parse().map_err(|_| not_id())?;
            s.get_user(id).await?;
            (Res::Instance, entity_id.to_string())
        }
        "team" => {
            let team = s.get_team(entity_id.parse().map_err(|_| not_id())?).await?;
            (team_parent(team.organization_id), entity_id.to_string())
        }
        "team_member" => {
            let (team, _) = ids(entity_id)?;
            let team = s.get_team(team).await?;
            (Res::Team { org: team.organization_id, team: team.id }, entity_id.to_string())
        }
        "project" => {
            let project = s.get_project(entity_id.parse().map_err(|_| not_id())?).await?;
            let team = s.get_team(project.team_id).await?;
            (Res::Team { org: team.organization_id, team: team.id }, entity_id.to_string())
        }
        "organization" => {
            s.get_org(entity_id.parse().map_err(|_| not_id())?).await?;
            (Res::Instance, entity_id.to_string())
        }
        "organization_member" => {
            let (org, _) = ids(entity_id)?;
            s.get_org(org).await?;
            (Res::Org(org), entity_id.to_string())
        }
        "customer" => {
            if entity_id.is_empty() || entity_id.len() > 256 {
                return Err(Problem::invalid("`entity_id` must be 1 to 256 bytes"));
            }
            (team_parent(organization_id), customer_entity(organization_id, entity_id))
        }
        "tag" => {
            if entity_id.is_empty() || entity_id.len() > 256 {
                return Err(Problem::invalid("`entity_id` must be 1 to 256 bytes"));
            }
            (Res::Instance, entity_id.to_string())
        }
        "provider" => {
            if st.engine.provider_default_is_public(entity_id).is_none() {
                return Err(Problem::invalid(format!("unknown provider `{}`", entity_id)));
            }
            (Res::Instance, entity_id.to_string())
        }
        "deployment" => {
            if !st.engine.has_deployment(entity_id) {
                return Err(Problem::invalid(format!("unknown deployment `{}`", entity_id)));
            }
            (Res::Instance, entity_id.to_string())
        }
        "access_group" => {
            // By the name it has in the configuration, or its id.
            if st.config_access_group(entity_id) {
                (Res::Instance, entity_id.to_string())
            } else {
                let id: Uuid = entity_id.parse().map_err(|_| not_id())?;
                let group = s.get_access_group(id).await?;
                (group.organization_id.map(Res::Org).unwrap_or(Res::Instance), entity_id.to_string())
            }
        }
        _ => return Err(Problem::invalid("unknown `entity_type`")),
    })
}

pub(crate) async fn assign(State(st): St, p: Principal, Path(id): Path<Uuid>, Json(b): Json<AssignBody>) -> ApiResult {
    let s = p.db()?;
    let budget = load(s, &p, id).await?;
    let (res, entity_id) = authority(s, &st, &b.entity_type, &b.entity_id, b.organization_id).await?;
    p.require("budgets:write", "budgets:read", res)?;
    if b.organization_id.is_some() && b.entity_type != "customer" {
        return Err(Problem::invalid("`organization_id` applies to customers only"));
    }
    // An organization's budget is for use within it.
    if let Some(org) = budget.organization_id {
        let inside = match res {
            Res::Org(o) => o == org,
            Res::Team { org: o, .. } | Res::Project { org: o, .. } => o == Some(org),
            Res::Instance => false,
        };
        if !inside {
            return Err(Problem::invalid("this budget belongs to another organization"));
        }
    }
    let model = b.model.unwrap_or_default();
    if model.starts_with("group:") {
        return Err(Problem::invalid(
            "a budget's `model` is a model name or pattern; access groups are not supported here yet",
        ));
    }
    if let Some(fallback) = &b.fallback_model {
        if budget.per_session {
            return Err(Problem::invalid("`fallback_model` is not available on a per-session budget"));
        }
        if !st.engine.has_model(fallback) {
            return Err(Problem::invalid(format!("`{fallback}` is not a model this gateway serves")));
        }
    }
    let scope = audit_scope(res);
    let row = s
        .assign_budget(
            &p.actor(),
            &budget,
            &b.entity_type,
            &entity_id,
            &model,
            b.fallback_model.as_deref(),
            scope,
            first_reset(&budget, Utc::now()),
        )
        .await?;
    clear(&st);
    created(row)
}

/// Names one entity in a list query: both of `entity_type` and `entity_id`, or neither.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct EntityQuery {
    entity_type: Option<String>,
    entity_id: Option<String>,
    /// For a customer: the organization that names it.
    organization_id: Option<Uuid>,
}

impl EntityQuery {
    /// The entity as limits and assignments store it, if one was named.
    pub(crate) fn stored(&self) -> Result<Option<(String, String)>, Problem> {
        match (&self.entity_type, &self.entity_id) {
            (Some(kind), Some(id)) if kind == "customer" => {
                Ok(Some((kind.clone(), customer_entity(self.organization_id, id))))
            }
            (Some(_), Some(_)) if self.organization_id.is_some() => {
                Err(Problem::invalid("`organization_id` applies to customers only"))
            }
            (Some(kind), Some(id)) => Ok(Some((kind.clone(), id.clone()))),
            (None, None) if self.organization_id.is_none() => Ok(None),
            _ => Err(Problem::invalid("pass both `entity_type` and `entity_id`, or neither")),
        }
    }
}

/// An assignment with the budget it applies.
#[derive(serde::Serialize, JsonSchema)]
pub(crate) struct AssignmentWithBudget {
    #[serde(flatten)]
    assignment: BudgetAssignment,
    budget: Budget,
}

fn assignment_place(row: &BudgetAssignment) -> Res {
    match (row.team_id, row.organization_id) {
        (Some(team), org) => Res::Team { org, team },
        (None, Some(org)) => Res::Org(org),
        (None, None) => Res::Instance,
    }
}

/// Every budget applied to one entity, with each budget, as far as the caller may read them.
pub(crate) async fn assignments_of(p: Principal, Query(q): Query<EntityQuery>) -> ApiResult {
    let s = p.db()?;
    if !p.key_allows("budgets:read") {
        return Err(Problem::forbidden("read budgets with this key"));
    }
    let Some((kind, id)) = q.stored()? else {
        return Err(Problem::invalid("name the entity: `entity_type` and `entity_id`"));
    };
    let mut out = vec![];
    for assignment in s.budget_assignments_of(&kind, &id).await? {
        if !p.has("budgets:read", assignment_place(&assignment)) {
            continue;
        }
        let budget = s.get_budget(assignment.budget_id).await?;
        out.push(AssignmentWithBudget { assignment, budget });
    }
    ok(serde_json::json!({"data": out}))
}

pub(crate) async fn list_assignments(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    load(s, &p, id).await?;
    let data: Vec<BudgetAssignment> = s.list_budget_assignments(id).await?;
    ok(serde_json::json!({"data": data}))
}

async fn held_assignment(s: &Store, p: &Principal, id: Uuid) -> Result<BudgetAssignment, Problem> {
    let row = s.get_budget_assignment(id).await?;
    p.require("budgets:write", "budgets:read", assignment_place(&row))?;
    Ok(row)
}

pub(crate) async fn unassign(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    held_assignment(s, &p, id).await?;
    s.unassign_budget(&p.actor(), id).await?;
    clear(&st);
    no_content()
}

/// Starts this assignment's window over now, with nothing spent.
pub(crate) async fn reset(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let row = held_assignment(s, &p, id).await?;
    let budget = s.get_budget(row.budget_id).await?;
    let out = s.reset_budget_assignment(&p.actor(), id, first_reset(&budget, Utc::now())).await?;
    clear(&st);
    Ok(axum::response::IntoResponse::into_response((StatusCode::OK, Json(out))))
}
