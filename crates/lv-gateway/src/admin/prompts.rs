//! Prompts through the management API: made (shared, an organization's or a team's), given new
//! versions, one made live (publishing, or going back), filled to try, and listed with the
//! configuration file's.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
};
use chrono::{DateTime, Utc};
use lv_config::prompt::{PromptMessage, RenderError, message_variables, render_messages, template_problems};
use lv_store::{NewPrompt, Prompt, PromptVersion, PromptVersionValues};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{ApiResult, Principal, Problem, Res, created, no_content, ok};
use crate::{AppState, prompts::PromptDef};

type St = State<Arc<AppState>>;

/// A prompt as listed: one made here, or one from the configuration file (`source: file`).
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct PromptView {
    /// `null` for a prompt in the configuration file, which is named by its name instead.
    id: Option<Uuid>,
    name: String,
    description: Option<String>,
    /// `null` for a shared prompt.
    organization_id: Option<Uuid>,
    /// Set for a team's own prompt.
    team_id: Option<Uuid>,
    /// The version requests get unless they ask for another.
    live_version: Option<i32>,
    latest_version: i32,
    /// `runtime` or `file`.
    source: String,
    updated_by: Option<String>,
    updated_at: Option<DateTime<Utc>>,
    /// The live version, when one prompt is asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    live: Option<VersionView>,
}

/// One version of a prompt.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct VersionView {
    version: i32,
    messages: Vec<PromptMessage>,
    model: Option<String>,
    parameters: Map<String, Value>,
    /// The variables its messages use.
    variables: Vec<String>,
    note: Option<String>,
    created_by: Option<String>,
    created_at: Option<DateTime<Utc>>,
}

fn stored_view(p: &Prompt) -> PromptView {
    PromptView {
        id: Some(p.id),
        name: p.name.clone(),
        description: p.description.clone(),
        organization_id: p.organization_id,
        team_id: p.team_id,
        live_version: p.live_version,
        latest_version: p.latest_version,
        source: "runtime".into(),
        updated_by: Some(p.updated_by.clone()),
        updated_at: Some(p.updated_at),
        live: None,
    }
}

fn version_view(v: &PromptVersion) -> VersionView {
    VersionView {
        version: v.version,
        messages: v.messages.clone(),
        model: v.model.clone(),
        parameters: v.parameters.clone(),
        variables: v.variables.clone(),
        note: v.note.clone(),
        created_by: Some(v.created_by.clone()),
        created_at: Some(v.created_at),
    }
}

fn file_version(d: &PromptDef) -> VersionView {
    VersionView {
        version: 1,
        messages: d.messages.clone(),
        model: d.model.clone(),
        parameters: d.parameters.clone(),
        variables: message_variables(&d.messages).unwrap_or_default(),
        note: None,
        created_by: None,
        created_at: None,
    }
}

fn file_view(d: &PromptDef) -> PromptView {
    PromptView {
        id: None,
        name: d.name.clone(),
        description: d.description.clone(),
        organization_id: None,
        team_id: None,
        live_version: Some(1),
        latest_version: 1,
        source: "file".into(),
        updated_by: None,
        updated_at: None,
        live: None,
    }
}

fn res_of(org: Option<Uuid>, team: Option<Uuid>) -> Res {
    match (org, team) {
        (org, Some(team)) => Res::Team { org, team },
        (Some(org), None) => Res::Org(org),
        (None, None) => Res::Instance,
    }
}

/// A version's content.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct VersionBody {
    /// The template: `system`, `developer`, `user` or `assistant` messages, with `{{name}}` where a
    /// variable goes.
    messages: Vec<PromptMessage>,
    /// Used when a request names no model.
    #[serde(default)]
    model: Option<String>,
    /// Defaults for the request, such as `temperature`; what a request sets itself wins.
    #[serde(default)]
    parameters: Map<String, Value>,
    /// What changed, for whoever reads the versions later.
    #[serde(default)]
    note: Option<String>,
    /// Whether requests get this version from now on (default); otherwise it waits to be made live.
    #[serde(default = "yes")]
    live: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PromptBody {
    /// Letters, digits, `-` and `_`: what requests name as `prompt_id`. Unique where it is made.
    name: String,
    #[serde(default)]
    description: Option<String>,
    /// The organization it belongs to; left out with `team_id` for a shared prompt (instance
    /// administrators).
    #[serde(default)]
    organization_id: Option<Uuid>,
    /// The team it belongs to, found before its organization's and shared prompts of that name.
    #[serde(default)]
    team_id: Option<Uuid>,
    #[serde(flatten)]
    version: VersionBody,
}

fn version_values(b: &VersionBody) -> Result<PromptVersionValues, Problem> {
    let mut problems = template_problems(&b.messages, b.model.as_deref(), &b.parameters);
    if b.note.as_ref().is_some_and(|n| n.len() > 1000) {
        problems.push("`note`: at most 1000 characters".into());
    }
    if !problems.is_empty() {
        return Err(Problem::invalid(problems.join("; ")));
    }
    let variables = message_variables(&b.messages).map_err(Problem::invalid)?;
    Ok(PromptVersionValues {
        messages: b.messages.clone(),
        model: b.model.clone().filter(|m| !m.trim().is_empty()),
        parameters: b.parameters.clone(),
        variables,
        note: b.note.clone().filter(|n| !n.trim().is_empty()),
    })
}

fn description_problem(d: Option<&String>) -> Option<Problem> {
    d.is_some_and(|d| d.len() > 1000).then(|| Problem::invalid("`description`: at most 1000 characters"))
}

/// Every prompt the caller may see: the configuration file's and those made here.
pub(crate) async fn list(State(st): St, p: Principal) -> ApiResult {
    if !p.key_allows("prompts:read") {
        return Err(Problem::forbidden("read prompts (prompts:read)"));
    }
    let mut data: Vec<PromptView> =
        if reads_prompts_anywhere(&p) { st.prompts.iter().map(file_view).collect() } else { vec![] };
    if let Ok(db) = p.db() {
        data.extend(db.list_prompts().await?.iter().map(stored_view));
    }
    ok(json!({ "data": data }))
}

pub(crate) async fn create(State(st): St, p: Principal, Json(b): Json<PromptBody>) -> ApiResult {
    let s = p.db()?;
    let org = match b.team_id {
        Some(team) => {
            let t = s.get_team(team).await?;
            if b.organization_id.is_some_and(|o| Some(o) != t.organization_id) {
                return Err(Problem::invalid("`organization_id` is not the team's organization"));
            }
            t.organization_id
        }
        None => b.organization_id,
    };
    p.require("prompts:write", "prompts:read", res_of(org, b.team_id))?;
    if b.team_id.is_none()
        && let Some(o) = org
    {
        s.get_org(o).await?;
    }
    let mut problems = Vec::new();
    let valid_name = !b.name.is_empty()
        && b.name.len() <= 64
        && b.name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_');
    if !valid_name {
        problems.push("`name`: letters, digits, `-` and `_`, at most 64".to_string());
    }
    if org.is_none() && b.team_id.is_none() && st.prompts.iter().any(|d| d.name == b.name) {
        problems.push(format!("`name`: the configuration file already has a prompt named `{}`", b.name));
    }
    if !problems.is_empty() {
        return Err(Problem::invalid(problems.join("; ")));
    }
    if let Some(problem) = description_problem(b.description.as_ref()) {
        return Err(problem);
    }
    let values = version_values(&b.version)?;
    let new = NewPrompt {
        name: b.name.clone(),
        description: b.description.clone().filter(|d| !d.trim().is_empty()),
        organization_id: org,
        team_id: b.team_id,
    };
    let (prompt, version) = s.create_prompt(&p.actor(), &new, &values).await?;
    let mut view = stored_view(&prompt);
    view.live = Some(version_view(&version));
    created(view)
}

/// A prompt made here by its id, checked against what the caller may do with it.
async fn stored(p: &Principal, id: Uuid, write: bool) -> Result<Prompt, Problem> {
    let row = p.db()?.get_prompt(id).await?;
    let res = res_of(row.organization_id, row.team_id);
    // A shared prompt can be read by whoever reads prompts anywhere.
    if !write && matches!(res, Res::Instance) && reads_prompts_anywhere(p) {
        return Ok(row);
    }
    let perm = if write { "prompts:write" } else { "prompts:read" };
    p.require(perm, "prompts:read", res)?;
    Ok(row)
}

fn reads_prompts_anywhere(p: &Principal) -> bool {
    let v = p.visibility("prompts:read");
    p.key_allows("prompts:read")
        && (v.all || !v.org_ids.is_empty() || !v.team_ids.is_empty() || !v.project_ids.is_empty())
}

/// A prompt by its id, or the configuration file's by its name.
enum Found {
    Stored(Prompt),
    File(PromptDef),
}

async fn found(st: &AppState, p: &Principal, id: &str, write: bool) -> Result<Found, Problem> {
    if let Ok(uuid) = Uuid::parse_str(id) {
        return Ok(Found::Stored(stored(p, uuid, write).await?));
    }
    let def = st.prompts.iter().find(|d| d.name == id).ok_or_else(Problem::not_found)?;
    if !reads_prompts_anywhere(p) {
        return Err(Problem::forbidden("read prompts (prompts:read)"));
    }
    if write {
        return Err(Problem::invalid("this prompt is in the configuration file, and is changed there"));
    }
    Ok(Found::File(def.clone()))
}

pub(crate) async fn get(State(st): St, p: Principal, Path(id): Path<String>) -> ApiResult {
    match found(&st, &p, &id, false).await? {
        Found::Stored(row) => {
            let mut view = stored_view(&row);
            if let Some(v) = row.live_version {
                view.live = Some(version_view(&p.db()?.get_prompt_version(row.id, v).await?));
            }
            ok(view)
        }
        Found::File(def) => {
            let mut view = file_view(&def);
            view.live = Some(file_version(&def));
            ok(view)
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DescribeBody {
    description: Option<String>,
}

/// Changes a prompt's description; its messages change by adding a version.
pub(crate) async fn describe(
    State(st): St,
    p: Principal,
    Path(id): Path<String>,
    Json(b): Json<DescribeBody>,
) -> ApiResult {
    let Found::Stored(row) = found(&st, &p, &id, true).await? else { unreachable!("files are refused for writes") };
    if let Some(problem) = description_problem(b.description.as_ref()) {
        return Err(problem);
    }
    let description = b.description.as_deref().filter(|d| !d.trim().is_empty());
    ok(stored_view(&p.db()?.describe_prompt(&p.actor(), row.id, description).await?))
}

pub(crate) async fn delete(State(st): St, p: Principal, Path(id): Path<String>) -> ApiResult {
    let Found::Stored(row) = found(&st, &p, &id, true).await? else { unreachable!("files are refused for writes") };
    p.db()?.delete_prompt(&p.actor(), row.id).await?;
    no_content()
}

pub(crate) async fn versions(State(st): St, p: Principal, Path(id): Path<String>) -> ApiResult {
    match found(&st, &p, &id, false).await? {
        Found::Stored(row) => {
            let data: Vec<VersionView> = p.db()?.prompt_versions(row.id).await?.iter().map(version_view).collect();
            ok(json!({ "data": data }))
        }
        Found::File(def) => ok(json!({ "data": [file_version(&def)] })),
    }
}

pub(crate) async fn add_version(
    State(st): St,
    p: Principal,
    Path(id): Path<String>,
    Json(b): Json<VersionBody>,
) -> ApiResult {
    let Found::Stored(row) = found(&st, &p, &id, true).await? else { unreachable!("files are refused for writes") };
    let values = version_values(&b)?;
    let (prompt, version) = p.db()?.create_prompt_version(&p.actor(), row.id, &values, b.live).await?;
    let mut view = stored_view(&prompt);
    view.live = Some(version_view(&version));
    created(view)
}

pub(crate) async fn get_version(State(st): St, p: Principal, Path((id, version)): Path<(String, i32)>) -> ApiResult {
    match found(&st, &p, &id, false).await? {
        Found::Stored(row) => ok(version_view(&p.db()?.get_prompt_version(row.id, version).await?)),
        Found::File(def) if version == 1 => ok(file_version(&def)),
        Found::File(_) => Err(Problem::not_found()),
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LiveBody {
    /// The version requests get from now on.
    version: i32,
}

/// Makes a version live: a newer one to publish it, an older one to go back to it.
pub(crate) async fn set_live(
    State(st): St,
    p: Principal,
    Path(id): Path<String>,
    Json(b): Json<LiveBody>,
) -> ApiResult {
    let Found::Stored(row) = found(&st, &p, &id, true).await? else { unreachable!("files are refused for writes") };
    ok(stored_view(&p.db()?.set_live_prompt_version(&p.actor(), row.id, b.version).await?))
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RenderBody {
    /// The values for the prompt's variables.
    #[serde(default)]
    variables: Map<String, Value>,
    /// A version other than the live one.
    #[serde(default)]
    version: Option<i32>,
}

/// What a prompt's messages become with the given variables, or which variables are missing.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct Rendered {
    version: i32,
    /// `null` when a variable is missing.
    messages: Option<Vec<PromptMessage>>,
    model: Option<String>,
    parameters: Map<String, Value>,
    variables: Vec<String>,
    /// The variables not given.
    missing: Vec<String>,
}

pub(crate) async fn render(
    State(st): St,
    p: Principal,
    Path(id): Path<String>,
    Json(b): Json<RenderBody>,
) -> ApiResult {
    let v = match found(&st, &p, &id, false).await? {
        Found::Stored(row) => {
            let version = b.version.or(row.live_version).ok_or_else(Problem::not_found)?;
            version_view(&p.db()?.get_prompt_version(row.id, version).await?)
        }
        Found::File(def) if b.version.is_none_or(|v| v == 1) => file_version(&def),
        Found::File(_) => return Err(Problem::not_found()),
    };
    let (messages, missing) = match render_messages(&v.messages, &b.variables) {
        Ok(m) => (Some(m), vec![]),
        Err(RenderError::Missing(names)) => (None, names),
        Err(RenderError::Invalid(why)) => return Err(Problem::invalid(why)),
    };
    ok(Rendered {
        version: v.version,
        messages,
        model: v.model,
        parameters: v.parameters,
        variables: v.variables,
        missing,
    })
}
