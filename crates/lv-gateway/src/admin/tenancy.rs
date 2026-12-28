//! Organizations, teams, projects, users, memberships, roles and role bindings.
//!
//! A scope's model allow-list and blocked flag are its ceiling, so they are set from the
//! parent scope: an organization admin cannot widen or unblock their own organization.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
};
use lv_store::{PERMISSIONS, Project, ScopePatch, Store, Team, User, UserPatch, Visibility};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    ApiResult, PageQuery, Principal, Problem, Res, audit_scope, batch_response, check_batch_size, created,
    created_tagged, metadata_or_empty, no_content, ok, paged, tagged, valid_email, valid_name, validate_models,
};
use crate::AppState;

type St = State<Arc<AppState>>;

fn team_res(t: &Team) -> Res {
    Res::Team { org: t.organization_id, team: t.id }
}

/// Where a team's ceiling (models, blocked) is set from.
fn team_parent(t: &Team) -> Res {
    t.organization_id.map(Res::Org).unwrap_or(Res::Instance)
}

fn project_res(p: &Project, t: &Team) -> Res {
    Res::Project { org: t.organization_id, team: t.id, project: p.id }
}

async fn org_models(s: &Store, org: Option<Uuid>) -> Result<Vec<String>, Problem> {
    Ok(match org {
        Some(o) => s.get_org(o).await?.models,
        None => vec![],
    })
}

/// The resource a role binding's scope names (and that it exists).
pub(crate) async fn scope_res(s: &Store, scope_type: &str, scope_id: Option<Uuid>) -> Result<Res, Problem> {
    match (scope_type, scope_id) {
        ("instance", None) => Ok(Res::Instance),
        ("organization", Some(id)) => Ok(Res::Org(s.get_org(id).await?.id)),
        ("team", Some(id)) => Ok(team_res(&s.get_team(id).await?)),
        ("project", Some(id)) => {
            let p = s.get_project(id).await?;
            Ok(project_res(&p, &s.get_team(p.team_id).await?))
        }
        ("instance", Some(_)) => Err(Problem::invalid("instance bindings take no `scope_id`")),
        ("organization" | "team" | "project", None) => Err(Problem::invalid("`scope_id` is required for this scope")),
        _ => Err(Problem::invalid("`scope_type` must be instance, organization, team or project")),
    }
}

/// Whether `user` belongs to the scope (organization or team membership).
async fn is_member(s: &Store, res: Res, user: Uuid) -> Result<bool, Problem> {
    let vis = match res {
        Res::Instance => return Ok(true),
        Res::Org(o) => Visibility { org_ids: vec![o], ..Default::default() },
        Res::Team { team, .. } | Res::Project { team, .. } => Visibility { team_ids: vec![team], ..Default::default() },
    };
    Ok(s.user_visible(&vis, user).await?)
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PatchBody {
    name: Option<String>,
    description: Option<String>,
    models: Option<Vec<String>>,
    blocked: Option<bool>,
    metadata: Option<Value>,
    /// Teams only: members of the organization may join by themselves.
    self_join: Option<bool>,
    /// Teams only: whether its requests keep what was asked and answered, `default`, `on` or
    /// `off`. `off` on the team or the key wins.
    store_bodies: Option<super::keys::StoreBodies>,
    /// Customers only: regions requests may be served from; entries may end in `*`.
    allowed_regions: Option<Vec<String>>,
}

impl PatchBody {
    fn touches_ceiling(&self) -> bool {
        self.models.is_some() || self.blocked.is_some() || self.self_join.is_some() || self.store_bodies.is_some()
    }

    fn check_applies(&self, self_join: bool, regions: bool) -> Result<(), Problem> {
        if self.self_join.is_some() && !self_join {
            return Err(Problem::invalid("`self_join` applies to teams only"));
        }
        if self.store_bodies.is_some() && !self_join {
            return Err(Problem::invalid("`store_bodies` applies to teams and keys only"));
        }
        if self.allowed_regions.is_some() && !regions {
            return Err(Problem::invalid("`allowed_regions` applies to customers only"));
        }
        Ok(())
    }

    fn into_patch(self) -> Result<ScopePatch, Problem> {
        Ok(ScopePatch {
            name: self.name.as_deref().map(valid_name).transpose()?,
            description: self.description,
            models: self.models,
            blocked: self.blocked,
            metadata: self.metadata.map(|m| metadata_or_empty(Some(m))).transpose()?,
            self_join: self.self_join,
            store_bodies: self.store_bodies.map(|v| v.as_str().to_string()),
            allowed_regions: self.allowed_regions,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Me and roles
// ---------------------------------------------------------------------------------------------

pub(crate) async fn me(State(st): St, p: Principal) -> ApiResult {
    let user = match (p.user_id(), &st.store) {
        (Some(u), Some(s)) => Some(s.get_user(u).await?),
        _ => None,
    };
    ok(json!({
        "is_master": p.is_root(),
        "user": user,
        "key_id": p.auth.key_id,
        "scopes": p.auth.scopes,
        "grants": p.grants(),
    }))
}

pub(crate) async fn list_roles(p: Principal) -> ApiResult {
    ok(json!({"data": p.db()?.list_roles().await?}))
}

pub(crate) async fn list_permissions(_p: Principal) -> ApiResult {
    ok(json!({"data": PERMISSIONS.as_slice()}))
}

fn valid_permissions(permissions: &[String]) -> Result<(), Problem> {
    match permissions.iter().find(|p| !PERMISSIONS.contains(&p.as_str())) {
        Some(bad) => Err(Problem::invalid(format!("unknown permission `{bad}` (see /admin/v1/permissions)"))),
        None => Ok(()),
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RoleBody {
    id: String,
    name: String,
    description: Option<String>,
    permissions: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RolePatch {
    name: Option<String>,
    description: Option<String>,
    permissions: Option<Vec<String>>,
}

pub(crate) async fn create_role(p: Principal, Json(b): Json<RoleBody>) -> ApiResult {
    p.require("roles:write", "roles:read", Res::Instance)?;
    let id_ok = (1..=64).contains(&b.id.len())
        && b.id.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_');
    if !id_ok {
        return Err(Problem::invalid("`id` must be 1 to 64 lower-case letters, digits, `-` or `_`"));
    }
    valid_permissions(&b.permissions)?;
    created_tagged(&p.db()?.create_role(&p.actor(), &b.id, &valid_name(&b.name)?, b.description, &b.permissions).await?)
}

pub(crate) async fn update_role(p: Principal, Path(id): Path<String>, Json(b): Json<RolePatch>) -> ApiResult {
    p.require("roles:write", "roles:read", Res::Instance)?;
    if let Some(perms) = &b.permissions {
        valid_permissions(perms)?;
    }
    let name = b.name.as_deref().map(valid_name).transpose()?;
    tagged(&p.db()?.update_role(&p.actor(), &id, name, b.description, b.permissions).await?)
}

pub(crate) async fn delete_role(p: Principal, Path(id): Path<String>) -> ApiResult {
    p.require("roles:write", "roles:read", Res::Instance)?;
    p.db()?.delete_role(&p.actor(), &id).await?;
    no_content()
}

#[derive(Debug, Deserialize)]
pub(crate) struct BindingQuery {
    user_id: Option<Uuid>,
    scope_type: Option<String>,
    scope_id: Option<Uuid>,
}

pub(crate) async fn list_bindings(p: Principal, Query(q): Query<BindingQuery>) -> ApiResult {
    let s = p.db()?;
    let scope = match (&q.scope_type, q.scope_id) {
        (Some(t), Some(id)) => Some((t.as_str(), id)),
        (None, None) => None,
        _ => return Err(Problem::invalid("pass both `scope_type` and `scope_id`, or neither")),
    };
    let mut out = vec![];
    for b in s.list_bindings(q.user_id, scope).await? {
        let own = p.user_id() == Some(b.user_id);
        if own || p.is_root() || p.has("roles:read", scope_res(s, &b.scope_type, b.scope_id).await?) {
            out.push(b);
        }
    }
    ok(json!({"data": out}))
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BindingBody {
    user_id: Uuid,
    role: String,
    scope_type: String,
    scope_id: Option<Uuid>,
}

pub(crate) async fn create_binding(p: Principal, Json(b): Json<BindingBody>) -> ApiResult {
    let s = p.db()?;
    let res = scope_res(s, &b.scope_type, b.scope_id).await?;
    p.require("roles:write", "roles:read", res)?;
    s.get_user(b.user_id).await?;
    if !is_member(s, res, b.user_id).await? {
        return Err(Problem::invalid("the user must be a member of the scope before a role is bound there"));
    }
    let binding = s.create_binding(&p.actor(), b.user_id, &b.role, &b.scope_type, b.scope_id, audit_scope(res)).await?;
    created(binding)
}

pub(crate) async fn delete_binding(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let b = s.get_binding(id).await?;
    let res = scope_res(s, &b.scope_type, b.scope_id).await?;
    p.require("roles:write", "roles:read", res)?;
    s.delete_binding(&p.actor(), id, audit_scope(res)).await?;
    no_content()
}

// ---------------------------------------------------------------------------------------------
// Organizations
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OrgBody {
    name: String,
    #[serde(default)]
    models: Vec<String>,
    metadata: Option<Value>,
}

pub(crate) async fn list_orgs(p: Principal, Query(q): Query<PageQuery>) -> ApiResult {
    paged(p.db()?.list_orgs(&p.visibility("organizations:read"), q.page()).await?)
}

pub(crate) async fn create_org(p: Principal, Json(b): Json<OrgBody>) -> ApiResult {
    p.require("organizations:write", "organizations:read", Res::Instance)?;
    validate_models(p.db()?, &b.models, &[]).await?;
    let org = p.db()?.create_org(&p.actor(), &valid_name(&b.name)?, b.models, metadata_or_empty(b.metadata)?).await?;
    created_tagged(&org)
}

pub(crate) async fn get_org(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    p.require("organizations:read", "organizations:read", Res::Org(id))?;
    p.read(&p.db()?.get_org(id).await?)
}

pub(crate) async fn update_org(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    Json(b): Json<PatchBody>,
) -> ApiResult {
    let s = p.db()?;
    p.require("organizations:write", "organizations:read", Res::Org(id))?;
    if b.touches_ceiling() {
        p.require("organizations:write", "organizations:read", Res::Instance)
            .map_err(|_| Problem::forbidden("change an organization's models or blocked flag (instance permission)"))?;
    }
    if b.description.is_some() {
        return Err(Problem::invalid("organizations have no `description`"));
    }
    if let Some(m) = &b.models {
        validate_models(s, m, &[]).await?;
    }
    b.check_applies(false, false)?;
    let org = s.update_org(&p.actor(), id, b.into_patch()?).await?;
    st.auth_cache.clear();
    tagged(&org)
}

pub(crate) async fn delete_org(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    p.require("organizations:write", "organizations:read", Res::Org(id))?;
    p.require("organizations:write", "organizations:read", Res::Instance)
        .map_err(|_| Problem::forbidden("delete an organization (instance permission)"))?;
    p.db()?.delete_org(&p.actor(), id).await?;
    st.auth_cache.clear();
    no_content()
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct MemberBody {
    user_id: Uuid,
}

pub(crate) async fn org_members(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    p.require("organizations:read", "organizations:read", Res::Org(id))?;
    let s = p.db()?;
    s.get_org(id).await?;
    ok(json!({"data": s.org_members(id).await?}))
}

pub(crate) async fn add_org_member(p: Principal, Path(id): Path<Uuid>, Json(b): Json<MemberBody>) -> ApiResult {
    p.require("organizations.members:write", "organizations:read", Res::Org(id))?;
    let s = p.db()?;
    s.get_org(id).await?;
    s.get_user(b.user_id).await?;
    s.add_org_member(&p.actor(), id, b.user_id).await?;
    no_content()
}

pub(crate) async fn remove_org_member(p: Principal, Path((id, user)): Path<(Uuid, Uuid)>) -> ApiResult {
    p.require("organizations.members:write", "organizations:read", Res::Org(id))?;
    p.db()?.remove_org_member(&p.actor(), id, user).await?;
    no_content()
}

// ---------------------------------------------------------------------------------------------
// Teams
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TeamBody {
    name: String,
    organization_id: Option<Uuid>,
    #[serde(default)]
    models: Vec<String>,
    /// Members of the organization may join by themselves.
    #[serde(default)]
    self_join: bool,
    /// Whether its requests keep what was asked and answered: `default`, `on` or `off`.
    store_bodies: Option<super::keys::StoreBodies>,
    metadata: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TeamQuery {
    organization_id: Option<Uuid>,
}

pub(crate) async fn list_teams(p: Principal, Query(q): Query<TeamQuery>, Query(pg): Query<PageQuery>) -> ApiResult {
    paged(p.db()?.list_teams(&p.visibility("teams:read"), q.organization_id, pg.page()).await?)
}

pub(crate) async fn create_team(p: Principal, Json(b): Json<TeamBody>) -> ApiResult {
    let s = p.db()?;
    let parent = b.organization_id.map(Res::Org).unwrap_or(Res::Instance);
    p.require("teams:write", "organizations:read", parent)?;
    validate_models(s, &b.models, &[("organization", &org_models(s, b.organization_id).await?)]).await?;
    let team = s
        .create_team(&p.actor(), b.organization_id, &valid_name(&b.name)?, b.models, metadata_or_empty(b.metadata)?)
        .await?;
    let store_bodies = b.store_bodies.filter(|v| *v != super::keys::StoreBodies::Default);
    if b.self_join || store_bodies.is_some() {
        let patch = ScopePatch {
            self_join: b.self_join.then_some(true),
            store_bodies: store_bodies.map(|v| v.as_str().to_string()),
            ..Default::default()
        };
        return created_tagged(&s.update_team(&p.actor(), team.id, patch).await?);
    }
    created_tagged(&team)
}

/// Teams the caller could join. These may be teams they cannot otherwise see, so the database's view
/// is the system's, limited by the query to what is open to this person.
pub(crate) async fn available_teams(State(st): St, p: Principal) -> ApiResult {
    let user = p.user_id().ok_or_else(|| Problem::invalid("only a user can join a team"))?;
    let store = st.store.as_ref().ok_or_else(Problem::internal)?;
    let data: Vec<Value> = store
        .available_teams(user)
        .await?
        .into_iter()
        .map(|t| json!({"id": t.id, "name": t.name, "organization_id": t.organization_id}))
        .collect();
    ok(json!({"data": data}))
}

/// Joins an open team. Nothing beyond membership comes with it: roles are bound separately.
pub(crate) async fn join_team(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let user = p.user_id().ok_or_else(|| Problem::invalid("only a user can join a team"))?;
    if !p.key_allows("teams.members:write") {
        return Err(Problem::forbidden("join a team with this key"));
    }
    let store = st.store.as_ref().ok_or_else(Problem::internal)?;
    store.join_team(&p.actor(), id, user).await?;
    st.auth_cache.clear();
    no_content()
}

pub(crate) async fn get_team(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let team = p.db()?.get_team(id).await?;
    p.require("teams:read", "teams:read", team_res(&team))?;
    p.read(&team)
}

pub(crate) async fn update_team(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    Json(b): Json<PatchBody>,
) -> ApiResult {
    let s = p.db()?;
    let team = s.get_team(id).await?;
    p.require("teams:write", "teams:read", team_res(&team))?;
    if b.touches_ceiling() {
        p.require("teams:write", "teams:read", team_parent(&team)).map_err(|_| {
            Problem::forbidden("change a team's models or blocked flag (permission on its organization)")
        })?;
    }
    if let Some(m) = &b.models {
        validate_models(s, m, &[("organization", &org_models(s, team.organization_id).await?)]).await?;
    }
    if b.description.is_some() {
        return Err(Problem::invalid("teams have no `description`"));
    }
    b.check_applies(true, false)?;
    let team = s.update_team(&p.actor(), id, b.into_patch()?).await?;
    st.auth_cache.clear();
    tagged(&team)
}

pub(crate) async fn delete_team(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let team = s.get_team(id).await?;
    p.require("teams:write", "teams:read", team_res(&team))?;
    p.require("teams:write", "teams:read", team_parent(&team))
        .map_err(|_| Problem::forbidden("delete a team (permission on its organization)"))?;
    s.delete_team(&p.actor(), id).await?;
    st.auth_cache.clear();
    no_content()
}

pub(crate) async fn team_members(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let team = s.get_team(id).await?;
    p.require("teams:read", "teams:read", team_res(&team))?;
    ok(json!({"data": s.team_members(id).await?}))
}

async fn add_member(p: &Principal, team: &Team, user: Uuid) -> Result<(), Problem> {
    let s = p.db()?;
    s.get_user(user).await?;
    if let Some(org) = team.organization_id
        && !is_member(s, Res::Org(org), user).await?
    {
        return Err(Problem::invalid("the user must be a member of the team's organization first"));
    }
    Ok(s.add_team_member(&p.actor(), team, user).await?)
}

pub(crate) async fn add_team_member(p: Principal, Path(id): Path<Uuid>, Json(b): Json<MemberBody>) -> ApiResult {
    let team = p.db()?.get_team(id).await?;
    p.require("teams.members:write", "teams:read", team_res(&team))?;
    add_member(&p, &team, b.user_id).await?;
    no_content()
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BatchMembers {
    user_ids: Vec<Uuid>,
}

pub(crate) async fn batch_add_team_members(
    p: Principal,
    Path(id): Path<Uuid>,
    Json(b): Json<BatchMembers>,
) -> ApiResult {
    check_batch_size(b.user_ids.len())?;
    let team = p.db()?.get_team(id).await?;
    p.require("teams.members:write", "teams:read", team_res(&team))?;
    let mut outcomes = Vec::with_capacity(b.user_ids.len());
    for user in b.user_ids {
        outcomes.push(add_member(&p, &team, user).await.map(|()| json!({"user_id": user})));
    }
    batch_response(outcomes)
}

pub(crate) async fn remove_team_member(p: Principal, Path((id, user)): Path<(Uuid, Uuid)>) -> ApiResult {
    let s = p.db()?;
    let team = s.get_team(id).await?;
    p.require("teams.members:write", "teams:read", team_res(&team))?;
    s.remove_team_member(&p.actor(), &team, user).await?;
    no_content()
}

// ---------------------------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectBody {
    team_id: Uuid,
    name: String,
    description: Option<String>,
    #[serde(default)]
    models: Vec<String>,
    metadata: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ProjectQuery {
    team_id: Option<Uuid>,
}

pub(crate) async fn list_projects(
    p: Principal,
    Query(q): Query<ProjectQuery>,
    Query(pg): Query<PageQuery>,
) -> ApiResult {
    paged(p.db()?.list_projects(&p.visibility("projects:read"), q.team_id, pg.page()).await?)
}

pub(crate) async fn create_project(p: Principal, Json(b): Json<ProjectBody>) -> ApiResult {
    let s = p.db()?;
    let team = s.get_team(b.team_id).await?;
    p.require("projects:write", "teams:read", team_res(&team))?;
    validate_models(
        s,
        &b.models,
        &[("team", &team.models), ("organization", &org_models(s, team.organization_id).await?)],
    )
    .await?;
    let project = s
        .create_project(
            &p.actor(),
            &team,
            &valid_name(&b.name)?,
            b.description,
            b.models,
            metadata_or_empty(b.metadata)?,
        )
        .await?;
    created_tagged(&project)
}

async fn load_project(s: &Store, id: Uuid) -> Result<(Project, Team), Problem> {
    let project = s.get_project(id).await?;
    let team = s.get_team(project.team_id).await?;
    Ok((project, team))
}

pub(crate) async fn get_project(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let (project, team) = load_project(p.db()?, id).await?;
    p.require("projects:read", "projects:read", project_res(&project, &team))?;
    p.read(&project)
}

pub(crate) async fn update_project(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    Json(b): Json<PatchBody>,
) -> ApiResult {
    let s = p.db()?;
    let (project, team) = load_project(s, id).await?;
    p.require("projects:write", "projects:read", project_res(&project, &team))?;
    if b.touches_ceiling() {
        p.require("projects:write", "projects:read", team_res(&team))
            .map_err(|_| Problem::forbidden("change a project's models or blocked flag (permission on its team)"))?;
    }
    if let Some(m) = &b.models {
        validate_models(s, m, &[("team", &team.models), ("organization", &org_models(s, team.organization_id).await?)])
            .await?;
    }
    b.check_applies(false, false)?;
    let project = s.update_project(&p.actor(), id, team.organization_id, b.into_patch()?).await?;
    st.auth_cache.clear();
    tagged(&project)
}

pub(crate) async fn delete_project(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let (project, team) = load_project(s, id).await?;
    p.require("projects:write", "projects:read", project_res(&project, &team))?;
    p.require("projects:write", "projects:read", team_res(&team))
        .map_err(|_| Problem::forbidden("delete a project (permission on its team)"))?;
    s.delete_project(&p.actor(), id, team.organization_id).await?;
    st.auth_cache.clear();
    no_content()
}

// ---------------------------------------------------------------------------------------------
// Users
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UserBody {
    email: String,
    name: Option<String>,
    /// Creates the user as a member of this organization (needs `users:write` there only).
    organization_id: Option<Uuid>,
    metadata: Option<Value>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UserPatchBody {
    name: Option<String>,
    blocked: Option<bool>,
    metadata: Option<Value>,
    /// The models this user's keys may reach; empty means no restriction. Needs instance permission.
    models: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct UserQuery {
    /// Part of an email address or name.
    q: Option<String>,
}

pub(crate) async fn list_users(p: Principal, Query(q): Query<UserQuery>, Query(pg): Query<PageQuery>) -> ApiResult {
    paged(p.db()?.list_users(&p.visibility("users:read"), q.q.as_deref(), pg.page()).await?)
}

async fn make_user(st: &AppState, p: &Principal, b: UserBody) -> Result<User, Problem> {
    let s = p.db()?;
    let scope = b.organization_id.map(Res::Org).unwrap_or(Res::Instance);
    p.require("users:write", "organizations:read", scope)?;
    let email = valid_email(&b.email)?;
    if let Some(org) = b.organization_id {
        s.get_org(org).await?;
    }
    let name = b.name.as_deref().map(valid_name).transpose()?;
    let user = s.create_user_in(&p.actor(), &email, name, metadata_or_empty(b.metadata)?, b.organization_id).await?;
    crate::runtime::apply_user_defaults(st, &p.actor(), user.id).await;
    Ok(s.get_user(user.id).await.unwrap_or(user))
}

pub(crate) async fn create_user(State(st): St, p: Principal, Json(b): Json<UserBody>) -> ApiResult {
    created_tagged(&make_user(&st, &p, b).await?)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BatchUsers {
    items: Vec<Value>,
}

pub(crate) async fn batch_create_users(State(st): St, p: Principal, Json(b): Json<BatchUsers>) -> ApiResult {
    check_batch_size(b.items.len())?;
    let mut outcomes = Vec::with_capacity(b.items.len());
    for item in b.items {
        let outcome = match serde_json::from_value::<UserBody>(item) {
            Ok(user) => make_user(&st, &p, user).await.map(|u| json!(u)),
            Err(e) => Err(Problem::invalid(e.to_string())),
        };
        outcomes.push(outcome);
    }
    batch_response(outcomes)
}

pub(crate) async fn get_user(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    if !s.user_visible(&p.visibility("users:read"), id).await? {
        return Err(Problem::not_found());
    }
    p.read(&s.get_user(id).await?)
}

/// The organizations and teams a user belongs to.
#[derive(serde::Serialize, JsonSchema)]
pub(crate) struct Memberships {
    organizations: Vec<lv_store::Organization>,
    teams: Vec<Team>,
}

/// The organizations and teams a user belongs to, as far as the caller may read them.
pub(crate) async fn user_memberships(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    if !s.user_visible(&p.visibility("users:read"), id).await? {
        return Err(Problem::not_found());
    }
    s.get_user(id).await?;
    let (orgs, teams) = s.user_memberships(id).await?;
    let out = Memberships {
        organizations: orgs.into_iter().filter(|o| p.has("organizations:read", Res::Org(o.id))).collect(),
        teams: teams.into_iter().filter(|t| p.has("teams:read", team_res(t))).collect(),
    };
    ok(json!(out))
}

pub(crate) async fn update_user(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    Json(b): Json<UserPatchBody>,
) -> ApiResult {
    let s = p.db()?;
    if !s.user_visible(&p.visibility("users:read"), id).await? {
        return Err(Problem::not_found());
    }
    // Users are instance-wide: blocking one affects every organization they belong to.
    if let Some(models) = &b.models {
        validate_models(s, models, &[]).await?;
    }
    let allowed = if b.blocked.is_some() || b.models.is_some() {
        p.has("users:write", Res::Instance)
    } else {
        p.key_allows("users:write") && s.user_visible(&p.visibility("users:write"), id).await?
    };
    if !allowed {
        return Err(Problem::forbidden("change this user"));
    }
    let patch = UserPatch {
        name: b.name.as_deref().map(valid_name).transpose()?,
        blocked: b.blocked,
        metadata: b.metadata.map(|m| metadata_or_empty(Some(m))).transpose()?,
        models: b.models,
    };
    let user = s.update_user(&p.actor(), id, patch).await?;
    st.auth_cache.clear();
    tagged(&user)
}

pub(crate) async fn delete_user(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    if !s.user_visible(&p.visibility("users:read"), id).await? {
        return Err(Problem::not_found());
    }
    if !p.has("users:write", Res::Instance) {
        return Err(Problem::forbidden("delete users (instance permission)"));
    }
    s.delete_user(&p.actor(), id).await?;
    st.auth_cache.clear();
    no_content()
}

// ---------------------------------------------------------------------------------------------
// Customers
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CustomerBody {
    external_id: String,
    organization_id: Option<Uuid>,
    name: Option<String>,
    #[serde(default)]
    models: Vec<String>,
    /// Regions requests may be served from; empty means any. Entries may end in `*`.
    #[serde(default)]
    allowed_regions: Vec<String>,
    metadata: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CustomerQuery {
    organization_id: Option<Uuid>,
}

fn customer_res(org: Option<Uuid>) -> Res {
    org.map(Res::Org).unwrap_or(Res::Instance)
}

pub(crate) async fn list_customers(
    p: Principal,
    Query(q): Query<CustomerQuery>,
    Query(pg): Query<PageQuery>,
) -> ApiResult {
    paged(p.db()?.list_customers(&p.visibility("customers:read"), q.organization_id, pg.page()).await?)
}

pub(crate) async fn create_customer(State(st): St, p: Principal, Json(b): Json<CustomerBody>) -> ApiResult {
    let s = p.db()?;
    p.require("customers:write", "customers:read", customer_res(b.organization_id))?;
    let external_id = b.external_id.trim();
    if external_id.is_empty() || external_id.len() > 256 {
        return Err(Problem::invalid("`external_id` must be 1 to 256 bytes"));
    }
    validate_models(s, &b.models, &[("organization", &org_models(s, b.organization_id).await?)]).await?;
    let name = b.name.as_deref().map(valid_name).transpose()?;
    let customer = s
        .create_customer(
            &p.actor(),
            b.organization_id,
            external_id,
            name,
            b.models,
            b.allowed_regions,
            metadata_or_empty(b.metadata)?,
        )
        .await?;
    st.auth_cache.clear();
    created_tagged(&customer)
}

pub(crate) async fn get_customer(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let customer = p.db()?.get_customer(id).await?;
    if !p.has("customers:read", customer_res(customer.organization_id)) {
        return Err(Problem::not_found());
    }
    p.read(&customer)
}

pub(crate) async fn update_customer(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    Json(b): Json<PatchBody>,
) -> ApiResult {
    let s = p.db()?;
    let customer = s.get_customer(id).await?;
    let res = customer_res(customer.organization_id);
    if !p.has("customers:read", res) && !p.has("customers:write", res) {
        return Err(Problem::not_found());
    }
    p.require("customers:write", "customers:read", res)?;
    if b.description.is_some() {
        return Err(Problem::invalid("customers have no `description`"));
    }
    b.check_applies(false, true)?;
    if let Some(m) = &b.models {
        validate_models(s, m, &[("organization", &org_models(s, customer.organization_id).await?)]).await?;
    }
    let customer = s.update_customer(&p.actor(), id, b.into_patch()?).await?;
    st.auth_cache.clear();
    tagged(&customer)
}

pub(crate) async fn delete_customer(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let customer = s.get_customer(id).await?;
    let res = customer_res(customer.organization_id);
    if !p.has("customers:read", res) && !p.has("customers:write", res) {
        return Err(Problem::not_found());
    }
    p.require("customers:write", "customers:read", res)?;
    s.delete_customer(&p.actor(), id).await?;
    st.auth_cache.clear();
    no_content()
}
