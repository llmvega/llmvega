//! Invitations, access groups and password resets.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Duration, Utc};
use lv_store::{AccessGroup, Invitation, NewInvitation};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    ApiResult, PageQuery, Principal, Problem, Res, body_tagged, created_tagged, no_content, paged, tagged, valid_email,
    valid_name, validate_models,
};
use crate::{AppState, session};

const DEFAULT_INVITATION_SECS: u64 = 7 * 24 * 3600;
const MAX_INVITATION_SECS: u64 = 30 * 24 * 3600;

type St = State<Arc<AppState>>;

// ---------------------------------------------------------------------------------------------
// Invitations
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct InvitationBody {
    email: String,
    organization_id: Option<Uuid>,
    team_id: Option<Uuid>,
    /// Bound at the invitation's scope on acceptance. It cannot exceed what the inviter holds there.
    role: Option<String>,
    expires_in_secs: Option<u64>,
    /// Mail the link to the invitee, when this gateway can send mail. On by default.
    send_email: Option<bool>,
}

/// An invitation with its token, which only this response carries.
#[derive(Serialize, JsonSchema)]
pub(crate) struct InvitationWithToken {
    #[serde(flatten)]
    pub(crate) invitation: Invitation,
    /// Send this to the invitee; it cannot be retrieved again.
    pub(crate) token: String,
    /// Whether the invitation was mailed. When false, passing it on is up to you.
    pub(crate) email_sent: bool,
}

impl super::Versioned for Invitation {
    fn version(&self) -> DateTime<Utc> {
        self.updated_at
    }
}

impl super::Versioned for AccessGroup {
    fn version(&self) -> DateTime<Utc> {
        self.updated_at
    }
}

pub(crate) async fn create_invitation(State(st): St, p: Principal, Json(b): Json<InvitationBody>) -> ApiResult {
    let s = p.db()?;
    let (org, team) = match b.team_id {
        Some(id) => {
            let team = s.get_team(id).await?;
            if b.organization_id.is_some() && b.organization_id != team.organization_id {
                return Err(Problem::invalid("`organization_id` does not match the team's organization"));
            }
            (team.organization_id, Some(team.id))
        }
        None => (b.organization_id, None),
    };
    let res = match (team, org) {
        (Some(team), org) => Res::Team { org, team },
        (None, Some(org)) => Res::Org(org),
        (None, None) => Res::Instance,
    };
    p.require("invitations:write", "teams:read", res)?;
    if let Some(org) = org {
        s.get_org(org).await?;
    }
    if let Some(role) = &b.role {
        let role = s.get_role(role).await.map_err(|_| Problem::invalid(format!("unknown role `{role}`")))?;
        // An invitation must not be a way to hand out more than the inviter holds.
        let within = role.permissions.iter().all(|perm| p.has(perm, res));
        if !within {
            return Err(Problem::forbidden(&format!(
                "invite someone as `{}`, which exceeds what you hold here",
                role.id
            )));
        }
    }
    let secs = b.expires_in_secs.unwrap_or(DEFAULT_INVITATION_SECS);
    if secs == 0 || secs > MAX_INVITATION_SECS {
        return Err(Problem::invalid("`expires_in_secs` must be between 1 and 30 days"));
    }
    let token = session::new_invitation_token();
    let row = NewInvitation {
        token_hash: session::invitation_hash(session::pepper(&st)?, &token),
        email: valid_email(&b.email)?,
        organization_id: org,
        team_id: team,
        role_id: b.role,
        expires_at: Utc::now() + Duration::seconds(secs as i64),
    };
    let invitation = s.create_invitation(&p.actor(), row).await?;
    let version = invitation.updated_at;
    let mut email_sent = false;
    if let (Some(mailer), true) = (&st.mailer, b.send_email.unwrap_or(true)) {
        let link = mailer.link(&format!("/accept-invitation?token={token}"));
        let mail = format!(
            "You have been invited to join a LLMVega gateway.\n\nTo accept, open this link before {}:\n{link}\n\nThe invitation token, if your tool asks for it:\n{token}\n",
            invitation.expires_at.to_rfc2822()
        );
        // The invitation stands either way: the response carries the token to pass on by hand.
        match mailer.send(&invitation.email, "You have been invited", mail).await {
            Ok(()) => email_sent = true,
            Err(e) => tracing::warn!(invitation = %invitation.id, error = %e, "cannot mail an invitation"),
        }
    }
    body_tagged(StatusCode::CREATED, InvitationWithToken { invitation, token, email_sent }, version)
}

pub(crate) async fn list_invitations(p: Principal, Query(q): Query<PageQuery>) -> ApiResult {
    paged(p.db()?.list_invitations(&p.visibility("invitations:write"), q.page()).await?)
}

fn invitation_res(inv: &Invitation) -> Res {
    match (inv.team_id, inv.organization_id) {
        (Some(team), org) => Res::Team { org, team },
        (None, Some(org)) => Res::Org(org),
        (None, None) => Res::Instance,
    }
}

pub(crate) async fn get_invitation(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let inv = p.db()?.get_invitation(id).await?;
    p.require("invitations:write", "invitations:write", invitation_res(&inv))?;
    p.read(&inv)
}

pub(crate) async fn revoke_invitation(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let inv = s.get_invitation(id).await?;
    p.require("invitations:write", "invitations:write", invitation_res(&inv))?;
    s.revoke_invitation(&p.actor(), id).await?;
    no_content()
}

// ---------------------------------------------------------------------------------------------
// Password resets
// ---------------------------------------------------------------------------------------------

#[derive(Serialize, JsonSchema)]
pub(crate) struct ResetToken {
    /// Single-use; send it to the user to redeem at `POST /auth/password/reset`.
    pub(crate) token: String,
    pub(crate) expires_at: DateTime<Utc>,
}

/// Owner only: whoever can reset a password can become that user, including other admins.
pub(crate) async fn issue_password_reset(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    p.require("roles:write", "roles:read", Res::Instance)?;
    p.db()?.get_user(id).await?;
    let (token, expires_at) = session::issue_reset(&st, &p.actor(), id).await?;
    Ok(axum::response::IntoResponse::into_response((StatusCode::CREATED, Json(ResetToken { token, expires_at }))))
}

// ---------------------------------------------------------------------------------------------
// Access groups
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GroupBody {
    name: String,
    organization_id: Option<Uuid>,
    description: Option<String>,
    #[serde(default)]
    models: Vec<String>,
    /// MCP servers, by name, granted together by granting `group:<id>` (object_type `mcp_server`).
    #[serde(default)]
    mcp_servers: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GroupPatch {
    name: Option<String>,
    description: Option<String>,
    models: Option<Vec<String>>,
    mcp_servers: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GroupQuery {
    organization_id: Option<Uuid>,
}

fn group_res(org: Option<Uuid>) -> Res {
    org.map(Res::Org).unwrap_or(Res::Instance)
}

async fn check_group_models(s: &lv_store::Store, org: Option<Uuid>, models: &[String]) -> Result<(), Problem> {
    if models.iter().any(|m| m.starts_with("group:")) {
        return Err(Problem::invalid("an access group cannot contain another group"));
    }
    let ceiling = match org {
        Some(o) => s.get_org(o).await?.models,
        None => vec![],
    };
    validate_models(s, models, &[("organization", &ceiling)]).await
}

/// Each server must exist, once, and be shared or the group's organization's own.
async fn check_group_servers(st: &AppState, org: Option<Uuid>, names: &[String]) -> Result<(), Problem> {
    if names.len() > 500 {
        return Err(Problem::invalid("`mcp_servers`: at most 500"));
    }
    if names.is_empty() {
        return Ok(());
    }
    let servers = st.mcp.servers(st).await.map_err(|e| Problem::invalid(e.message))?;
    for (i, name) in names.iter().enumerate() {
        if names[..i].contains(name) {
            return Err(Problem::invalid(format!("`mcp_servers` names `{name}` twice")));
        }
        let server = servers
            .iter()
            .find(|d| &d.name == name)
            .ok_or_else(|| Problem::invalid(format!("no MCP server is named `{name}`")))?;
        if server.organization_id.is_some() && server.organization_id != org {
            return Err(Problem::invalid(format!(
                "`{name}` belongs to an organization, and only that organization's groups may hold it"
            )));
        }
    }
    Ok(())
}

pub(crate) async fn list_groups(p: Principal, Query(q): Query<GroupQuery>, Query(pg): Query<PageQuery>) -> ApiResult {
    paged(p.db()?.list_access_groups(&p.visibility("access_groups:read"), q.organization_id, pg.page()).await?)
}

pub(crate) async fn create_group(State(st): St, p: Principal, Json(b): Json<GroupBody>) -> ApiResult {
    let s = p.db()?;
    p.require("access_groups:write", "access_groups:read", group_res(b.organization_id))?;
    check_group_models(s, b.organization_id, &b.models).await?;
    check_group_servers(&st, b.organization_id, &b.mcp_servers).await?;
    let name = valid_name(&b.name)?;
    let group =
        s.create_access_group(&p.actor(), b.organization_id, &name, b.description, &b.models, &b.mcp_servers).await?;
    created_tagged(&group)
}

/// Shared groups (no organization) are readable by anyone; the store's policies hide the rest.
pub(crate) async fn get_group(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let group = p.db()?.get_access_group(id).await?;
    if group.organization_id.is_some() && !p.has("access_groups:read", group_res(group.organization_id)) {
        return Err(Problem::not_found());
    }
    p.read(&group)
}

pub(crate) async fn update_group(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    Json(b): Json<GroupPatch>,
) -> ApiResult {
    let s = p.db()?;
    let group = s.get_access_group(id).await?;
    p.require("access_groups:write", "access_groups:read", group_res(group.organization_id))?;
    if let Some(models) = &b.models {
        check_group_models(s, group.organization_id, models).await?;
    }
    if let Some(servers) = &b.mcp_servers {
        check_group_servers(&st, group.organization_id, servers).await?;
    }
    let name = b.name.as_deref().map(valid_name).transpose()?;
    let group = s.update_access_group(&p.actor(), id, name, b.description, b.models, b.mcp_servers).await?;
    st.auth_cache.clear();
    if let Some(budgets) = &st.budgets {
        budgets.clear();
    }
    tagged(&group)
}

pub(crate) async fn delete_group(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let group = s.get_access_group(id).await?;
    p.require("access_groups:write", "access_groups:read", group_res(group.organization_id))?;
    s.delete_access_group(&p.actor(), id).await?;
    st.auth_cache.clear();
    if let Some(budgets) = &st.budgets {
        budgets.clear();
    }
    no_content()
}
