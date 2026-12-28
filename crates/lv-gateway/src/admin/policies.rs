//! Policies: named, versioned sets of guardrails with the conditions they apply under, attached to
//! the instance, keys, teams, projects, organizations, models or tags. Instance administrators make
//! and publish them; anyone who may attach guardrails somewhere may attach policies there.

use std::{collections::BTreeSet, sync::Arc};

use axum::{
    Json,
    extract::{Path, Query, State},
};
use lv_guardrails::{CheckContext, CheckRequest, Phase, Text};
use lv_store::{
    NewPolicyAttachment, Policy, PolicyAttachment, PolicyConditions, PolicyImpact, PolicyReach, PolicyVersion,
    PolicyVersionValues,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use uuid::Uuid;

use super::{
    ApiResult, Principal, Problem, Res, created,
    guardrails::{may_read_some, place_of},
    no_content, ok,
};
use crate::{
    AppState,
    guardrails::{Reason, Subject},
};

type St = State<Arc<AppState>>;

/// The kinds of call a policy can be conditioned on: those guardrails look at.
pub(crate) const CALL_TYPES: [&str; 9] =
    ["chat", "completion", "embedding", "rerank", "messages", "responses", "compaction", "gemini", "mcp_call"];

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct PolicyView {
    #[serde(flatten)]
    pub(crate) policy: Policy,
    /// The live version as made.
    pub(crate) live: Option<PolicyVersion>,
    /// What the live version comes to with what it inherits: the guardrails it applies.
    pub(crate) guardrails: Vec<String>,
    /// The conditions in force: its own, or its parent's when it has none.
    pub(crate) conditions: PolicyConditions,
    /// Where it is attached, as far as this caller may see.
    pub(crate) attachments: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct PolicyList {
    pub(crate) data: Vec<PolicyView>,
    /// The kinds of call conditions can name.
    pub(crate) call_types: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct PolicyVersionList {
    pub(crate) data: Vec<PolicyVersion>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct PolicyAttachmentList {
    pub(crate) data: Vec<PolicyAttachment>,
}

async fn known_guardrails(st: &AppState) -> Result<BTreeSet<String>, Problem> {
    let mut names: BTreeSet<String> = st.guardrails_config.iter().map(|g| g.name.clone()).collect();
    if let Some(store) = &st.store {
        names.extend(store.list_guardrails().await?.into_iter().map(|g| g.name));
    }
    Ok(names)
}

fn views(
    st: &AppState,
    policies: Vec<(Policy, Option<PolicyVersion>)>,
    attachments: &[PolicyAttachment],
) -> Vec<PolicyView> {
    let live = st.guardrails.as_ref().map(|r| r.policies());
    policies
        .into_iter()
        .map(|(policy, version)| {
            let resolved = live.as_ref().and_then(|l| l.live.get(&policy.id));
            PolicyView {
                guardrails: resolved.map(|r| r.guardrails.clone()).unwrap_or_default(),
                conditions: resolved.map(|r| r.conditions.clone()).unwrap_or_default(),
                attachments: attachments.iter().filter(|a| a.policy_id == policy.id).count(),
                live: version,
                policy,
            }
        })
        .collect()
}

pub(crate) async fn list(State(st): St, p: Principal) -> ApiResult {
    may_read_some(&p)?;
    // Read as the system, as guardrails are: a tenant administrator sees which policies exist.
    let store = st.store.as_ref().ok_or_else(|| Problem::invalid("policies need a database"))?;
    let live = store.live_policies().await?;
    let mut rows: Vec<(Policy, Option<PolicyVersion>)> = Vec::new();
    for policy in store.list_policies().await? {
        let version = live.iter().find(|(p, _)| p.id == policy.id).map(|(_, v)| v.clone());
        rows.push((policy, version));
    }
    let attachments = p.db()?.list_policy_attachments().await?;
    ok(PolicyList {
        data: views(&st, rows, &attachments),
        call_types: CALL_TYPES.iter().map(|c| c.to_string()).collect(),
    })
}

async fn one(st: &AppState, p: &Principal, id: Uuid) -> Result<PolicyView, Problem> {
    let store = st.store.as_ref().ok_or_else(Problem::not_found)?;
    let policy = store.policy(id).await?.ok_or_else(Problem::not_found)?;
    let version = match policy.live_version {
        Some(v) => store.policy_version(id, v).await?,
        None => None,
    };
    let attachments = p.db()?.list_policy_attachments().await?;
    Ok(views(st, vec![(policy, version)], &attachments).remove(0))
}

pub(crate) async fn get(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    may_read_some(&p)?;
    ok(one(&st, &p, id).await?)
}

/// A version's contents, as made or saved.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicyVersionBody")]
pub(crate) struct VersionBody {
    /// Guardrails by name, from the configuration file or added here.
    #[serde(default)]
    pub(crate) guardrails: Vec<String>,
    /// Guardrails inherited from the parent policy to leave out.
    #[serde(default)]
    pub(crate) exempt: Vec<String>,
    #[serde(default)]
    pub(crate) conditions: PolicyConditions,
    /// What changed and why.
    #[serde(default)]
    pub(crate) note: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicyCreateBody")]
pub(crate) struct CreateBody {
    /// Letters, digits, `-` and `_`, at most 64.
    name: String,
    #[serde(default)]
    description: Option<String>,
    /// A policy to build on: its live version's guardrails apply too, less those exempted.
    #[serde(default)]
    parent_id: Option<Uuid>,
    #[serde(flatten)]
    first: VersionBody,
}

/// What a version may say, given where it sits: the guardrails it names exist, it exempts only
/// what it inherits, and its conditions name things there are.
async fn checked(st: &AppState, parent_id: Option<Uuid>, v: VersionBody) -> Result<PolicyVersionValues, Problem> {
    let known = known_guardrails(st).await?;
    let mut problems = Vec::new();
    let tidy = |list: Vec<String>| -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for item in list.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            if !out.contains(&item) {
                out.push(item);
            }
        }
        out
    };
    let guardrails = tidy(v.guardrails);
    let exempt = tidy(v.exempt);
    for g in guardrails.iter().filter(|g| !known.contains(*g)) {
        problems.push(format!("there is no guardrail named `{g}`"));
    }
    if !exempt.is_empty() {
        let inherited = match (parent_id, st.guardrails.as_ref()) {
            (Some(parent), Some(registry)) => {
                registry.policies().live.get(&parent).map(|p| p.guardrails.clone()).unwrap_or_default()
            }
            _ => vec![],
        };
        for g in exempt.iter().filter(|g| !inherited.contains(*g)) {
            problems.push(format!("`{g}` is not inherited from the parent policy, so it cannot be exempted"));
        }
    }
    if guardrails.is_empty() && parent_id.is_none() {
        problems.push("a policy needs a guardrail, or a parent policy to build on".into());
    }
    let conditions = PolicyConditions {
        models: tidy(v.conditions.models),
        tags: tidy(v.conditions.tags),
        call_types: tidy(v.conditions.call_types),
    };
    for c in conditions.call_types.iter().filter(|c| !CALL_TYPES.contains(&c.as_str())) {
        problems.push(format!("`{c}` is not a kind of call guardrails look at ({})", CALL_TYPES.join(", ")));
    }
    let note = v.note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    if note.as_ref().is_some_and(|n| n.chars().count() > 1000) {
        problems.push("a note is at most 1000 characters".into());
    }
    if !problems.is_empty() {
        return Err(Problem::invalid(problems.join("; ")));
    }
    Ok(PolicyVersionValues { guardrails, exempt, conditions, note })
}

/// Refuses a parent that is the policy itself or builds on it, which would loop.
async fn check_parent(st: &AppState, id: Option<Uuid>, parent: Uuid) -> Result<(), Problem> {
    let store = st.store.as_ref().ok_or_else(Problem::not_found)?;
    let mut next = Some(parent);
    let mut depth = 0;
    while let Some(at) = next {
        if Some(at) == id {
            return Err(Problem::invalid("a policy cannot build on itself, or on a policy that builds on it"));
        }
        let p = store.policy(at).await?.ok_or_else(|| Problem::invalid("there is no parent policy with that id"))?;
        next = p.parent_id;
        depth += 1;
        if depth > 16 {
            return Err(Problem::invalid("policies build on each other at most 16 deep"));
        }
    }
    Ok(())
}

async fn refreshed(st: &AppState) {
    crate::guardrails::refresh(st).await;
}

pub(crate) async fn create(State(st): St, p: Principal, Json(b): Json<CreateBody>) -> ApiResult {
    p.require("guardrails:write", "guardrails:read", Res::Instance)?;
    let s = p.db()?;
    let name = b.name.trim();
    if name.is_empty() || name.len() > 64 || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err(Problem::invalid("a policy's name is letters, digits, `-` and `_`, at most 64"));
    }
    if let Some(parent) = b.parent_id {
        check_parent(&st, None, parent).await?;
    }
    let description = b.description.as_deref().map(str::trim).filter(|d| !d.is_empty());
    let first = checked(&st, b.parent_id, b.first).await?;
    let policy = s.create_policy(&p.actor(), name, description, b.parent_id, &first).await?;
    refreshed(&st).await;
    created(one(&st, &p, policy.id).await?)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicyUpdateBody")]
pub(crate) struct UpdateBody {
    /// `null` removes it.
    #[serde(default, deserialize_with = "super::keys::double_option")]
    #[schemars(with = "Option<String>")]
    description: Option<Option<String>>,
    /// `null` makes it stand alone.
    #[serde(default, deserialize_with = "super::keys::double_option")]
    #[schemars(with = "Option<Uuid>")]
    parent_id: Option<Option<Uuid>>,
}

pub(crate) async fn update(State(st): St, p: Principal, Path(id): Path<Uuid>, Json(b): Json<UpdateBody>) -> ApiResult {
    p.require("guardrails:write", "guardrails:read", Res::Instance)?;
    let s = p.db()?;
    if let Some(Some(parent)) = b.parent_id {
        check_parent(&st, Some(id), parent).await?;
    }
    let description = b.description.as_ref().map(|d| d.as_deref().map(str::trim).filter(|d| !d.is_empty()));
    s.update_policy(&p.actor(), id, description, b.parent_id).await?.ok_or_else(Problem::not_found)?;
    refreshed(&st).await;
    ok(one(&st, &p, id).await?)
}

pub(crate) async fn delete(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    p.require("guardrails:write", "guardrails:read", Res::Instance)?;
    if !p.db()?.delete_policy(&p.actor(), id).await? {
        return Err(Problem::not_found());
    }
    refreshed(&st).await;
    no_content()
}

pub(crate) async fn versions(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    may_read_some(&p)?;
    let store = st.store.as_ref().ok_or_else(Problem::not_found)?;
    store.policy(id).await?.ok_or_else(Problem::not_found)?;
    ok(PolicyVersionList { data: store.policy_versions(id).await? })
}

pub(crate) async fn version(State(st): St, p: Principal, Path((id, version)): Path<(Uuid, i32)>) -> ApiResult {
    may_read_some(&p)?;
    let store = st.store.as_ref().ok_or_else(Problem::not_found)?;
    ok(store.policy_version(id, version).await?.ok_or_else(Problem::not_found)?)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicyAddVersionBody")]
pub(crate) struct AddVersionBody {
    #[serde(flatten)]
    version: VersionBody,
    /// Makes it live at once; otherwise it waits to be published.
    #[serde(default)]
    publish: bool,
}

pub(crate) async fn add_version(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    Json(b): Json<AddVersionBody>,
) -> ApiResult {
    p.require("guardrails:write", "guardrails:read", Res::Instance)?;
    let s = p.db()?;
    let policy = s.policy(id).await?.ok_or_else(Problem::not_found)?;
    let values = checked(&st, policy.parent_id, b.version).await?;
    let version = s.add_policy_version(&p.actor(), id, &values, b.publish).await?.ok_or_else(Problem::not_found)?;
    refreshed(&st).await;
    created(version)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicyPublishBody")]
pub(crate) struct PublishBody {
    /// The version to make live.
    version: i32,
}

/// Makes a version live: a newer one to publish it, or an older one to roll back.
pub(crate) async fn publish(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    Json(b): Json<PublishBody>,
) -> ApiResult {
    p.require("guardrails:write", "guardrails:read", Res::Instance)?;
    p.db()?.set_live_policy_version(&p.actor(), id, b.version).await?.ok_or_else(Problem::not_found)?;
    refreshed(&st).await;
    ok(one(&st, &p, id).await?)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyCompareQuery")]
pub(crate) struct CompareQuery {
    /// The earlier version.
    from: i32,
    /// The later version.
    to: i32,
}

/// One condition that differs between two versions.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct ConditionChange {
    /// `models`, `tags` or `call_types`.
    field: String,
    added: Vec<String>,
    removed: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct PolicyComparison {
    from: PolicyVersion,
    to: PolicyVersion,
    guardrails_added: Vec<String>,
    guardrails_removed: Vec<String>,
    exempt_added: Vec<String>,
    exempt_removed: Vec<String>,
    conditions: Vec<ConditionChange>,
}

fn difference(before: &[String], after: &[String]) -> (Vec<String>, Vec<String>) {
    (
        after.iter().filter(|x| !before.contains(x)).cloned().collect(),
        before.iter().filter(|x| !after.contains(x)).cloned().collect(),
    )
}

pub(crate) fn compare_versions(from: PolicyVersion, to: PolicyVersion) -> PolicyComparison {
    let (guardrails_added, guardrails_removed) = difference(&from.guardrails, &to.guardrails);
    let (exempt_added, exempt_removed) = difference(&from.exempt, &to.exempt);
    let mut conditions = Vec::new();
    for (field, a, b) in [
        ("models", &from.conditions.models, &to.conditions.models),
        ("tags", &from.conditions.tags, &to.conditions.tags),
        ("call_types", &from.conditions.call_types, &to.conditions.call_types),
    ] {
        let (added, removed) = difference(a, b);
        if !added.is_empty() || !removed.is_empty() {
            conditions.push(ConditionChange { field: field.into(), added, removed });
        }
    }
    PolicyComparison { from, to, guardrails_added, guardrails_removed, exempt_added, exempt_removed, conditions }
}

pub(crate) async fn compare(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    Query(q): Query<CompareQuery>,
) -> ApiResult {
    may_read_some(&p)?;
    let store = st.store.as_ref().ok_or_else(Problem::not_found)?;
    let from = store.policy_version(id, q.from).await?.ok_or_else(Problem::not_found)?;
    let to = store.policy_version(id, q.to).await?.ok_or_else(Problem::not_found)?;
    ok(compare_versions(from, to))
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyImpactQuery")]
pub(crate) struct ImpactQuery {
    /// How many days back to look; 7 by default, 31 at most.
    days: Option<i64>,
    /// A version to estimate in place of the live one, before publishing it.
    version: Option<i32>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct PolicyImpactView {
    #[serde(flatten)]
    impact: PolicyImpact,
    /// The version estimated.
    version: Option<i32>,
    since: chrono::DateTime<chrono::Utc>,
    /// The guardrails each of those requests would have gone through.
    guardrails: Vec<String>,
}

/// How many recorded requests a version would have reached through the policy's attachments.
pub(crate) async fn impact(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    Query(q): Query<ImpactQuery>,
) -> ApiResult {
    p.require("guardrails:read", "guardrails:read", Res::Instance)?;
    p.require("requests:read", "requests:read", Res::Instance)?;
    let s = p.db()?;
    let policy = s.policy(id).await?.ok_or_else(Problem::not_found)?;
    let version_no = q.version.or(policy.live_version);
    let version = match version_no {
        Some(v) => Some(s.policy_version(id, v).await?.ok_or_else(Problem::not_found)?),
        None => None,
    };
    let days = q.days.unwrap_or(7);
    if !(1..=31).contains(&days) {
        return Err(Problem::invalid("`days` is 1 to 31"));
    }
    let since = chrono::Utc::now() - chrono::Duration::days(days);
    // The conditions in force: the version's own, else what it inherits.
    let inherited = st.guardrails.as_ref().and_then(|r| r.policies().live.get(&id).cloned());
    let conditions = match &version {
        Some(v) if !v.conditions.is_empty() => v.conditions.clone(),
        _ => inherited.as_ref().map(|i| i.conditions.clone()).unwrap_or_default(),
    };
    let guardrails = match (&version, &inherited) {
        (Some(_), Some(i)) if Some(i.version) == version_no => i.guardrails.clone(),
        (Some(v), _) => {
            // A version not yet live: its own guardrails over its parent's, less what it exempts.
            let parent = policy
                .parent_id
                .and_then(|pid| st.guardrails.as_ref().and_then(|r| r.policies().live.get(&pid).cloned()));
            let mut list: Vec<String> = parent
                .map(|p| p.guardrails)
                .unwrap_or_default()
                .into_iter()
                .filter(|g| !v.exempt.contains(g))
                .collect();
            for g in &v.guardrails {
                if !list.contains(g) {
                    list.push(g.clone());
                }
            }
            list
        }
        _ => vec![],
    };
    let mut reach = PolicyReach { since: Some(since), conditions, ..Default::default() };
    for a in s.list_policy_attachments().await?.into_iter().filter(|a| a.policy_id == id) {
        let uuid = Uuid::parse_str(&a.target_id).ok();
        match a.target_type.as_str() {
            "instance" => reach.everywhere = true,
            "key" => reach.keys.extend(uuid),
            "team" => reach.teams.extend(uuid),
            "project" => reach.projects.extend(uuid),
            "organization" => reach.organizations.extend(uuid),
            "model" => reach.models.push(a.target_id),
            "tag" => reach.tags.push(a.target_id),
            _ => {}
        }
    }
    let impact = s.policy_impact(&reach).await?;
    ok(PolicyImpactView { impact, version: version_no, since, guardrails })
}

// ---------------------------------------------------------------------------------------------
// Which guardrails apply, and trying them
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicyResolveBody")]
pub(crate) struct ResolveBody {
    /// A key: its team, project and organization count too, unless given.
    #[serde(default)]
    key_id: Option<Uuid>,
    #[serde(default)]
    team_id: Option<Uuid>,
    #[serde(default)]
    project_id: Option<Uuid>,
    #[serde(default)]
    organization_id: Option<Uuid>,
    /// The model group asked for.
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    /// `chat` by default.
    #[serde(default)]
    call_type: Option<String>,
    /// Guardrails the request names itself.
    #[serde(default)]
    guardrails: Vec<String>,
    /// A user's message to run the guardrails that look before the call over, as a test.
    #[serde(default)]
    text: Option<String>,
}

/// What one guardrail made of the test text.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct TrialOutcome {
    guardrail: String,
    /// `allowed`, `blocked`, `masked` or `failed`.
    result: String,
    ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// The text as it would go on, when masked.
    #[serde(skip_serializing_if = "Option::is_none")]
    masked: Option<String>,
    /// Whether a failure would let the request through (`on_error`).
    #[serde(skip_serializing_if = "Option::is_none")]
    let_through: Option<bool>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct Resolution {
    /// The guardrails that apply, by name.
    guardrails: Vec<String>,
    /// Why each applies; a guardrail can apply for more than one reason.
    reasons: Vec<Reason>,
    /// What those looking before the call made of `text`, in turn, as a request would meet them.
    trial: Vec<TrialOutcome>,
    /// Whether the test text would reach the model.
    allowed: Option<bool>,
}

/// Says which guardrails apply to a request like the one described, and why; given a text, runs
/// those that look before the call over it.
pub(crate) async fn resolve(State(st): St, p: Principal, Json(mut b): Json<ResolveBody>) -> ApiResult {
    p.require("guardrails:read", "guardrails:read", Res::Instance)?;
    let registry = st.guardrails.as_ref().ok_or_else(|| Problem::invalid("guardrails are not enabled"))?;
    if let Some(key) = b.key_id {
        // The key's place, as authentication fills it in.
        let k = p.db()?.get_key(key).await?;
        b.team_id = b.team_id.or(k.team_id);
        b.project_id = b.project_id.or(k.project_id);
        b.organization_id = b.organization_id.or(k.organization_id);
    }
    let call_type = b.call_type.clone().unwrap_or_else(|| "chat".into());
    if !CALL_TYPES.contains(&call_type.as_str()) {
        return Err(Problem::invalid(format!("`call_type` is one of {}", CALL_TYPES.join(", "))));
    }
    if let Some(unknown) = b.guardrails.iter().find(|n| !registry.has(n)) {
        return Err(Problem::invalid(format!("there is no guardrail in use named `{unknown}`")));
    }
    let subject = Subject {
        key_id: b.key_id,
        team_id: b.team_id,
        project_id: b.project_id,
        organization_id: b.organization_id,
        model: b.model.as_deref(),
        tags: &b.tags,
        tags_known: true,
        call_type: Some(&call_type),
        named: &b.guardrails,
    };
    let reasons = registry.reasons(&subject);
    let mut guardrails: Vec<String> = reasons.iter().map(|r| r.guardrail.clone()).collect();
    guardrails.sort();
    guardrails.dedup();
    let mut trial = Vec::new();
    let mut allowed = None;
    if let Some(mut text) = b.text.clone() {
        let mut through = true;
        for name in &guardrails {
            let Some(g) = registry.get(name) else { continue };
            if !g.config.phases.contains(&lv_config::GuardrailPhase::PreCall) {
                continue;
            }
            let request = CheckRequest {
                schema: lv_guardrails::SCHEMA.into(),
                phase: Phase::PreCall,
                streaming: false,
                texts: vec![Text { role: "user".into(), text: text.clone() }],
                tools: vec![],
                context: CheckContext {
                    request_id: Uuid::now_v7().to_string(),
                    call_type: call_type.clone(),
                    model: b.model.clone(),
                    key_id: b.key_id.map(|k| k.to_string()),
                    team_id: b.team_id.map(|t| t.to_string()),
                    project_id: b.project_id.map(|t| t.to_string()),
                    organization_id: b.organization_id.map(|t| t.to_string()),
                    tags: b.tags.clone(),
                    ..Default::default()
                },
            };
            let started = std::time::Instant::now();
            let outcome = g.check(&request).await;
            let ms = started.elapsed().as_millis() as u64;
            let entry = match outcome {
                Ok((lv_guardrails::Verdict::Allow, _)) => TrialOutcome {
                    guardrail: name.clone(),
                    result: "allowed".into(),
                    ms,
                    reason: None,
                    masked: None,
                    let_through: None,
                },
                Ok((lv_guardrails::Verdict::Block { reason }, _)) => {
                    through = false;
                    TrialOutcome {
                        guardrail: name.clone(),
                        result: "blocked".into(),
                        ms,
                        reason,
                        masked: None,
                        let_through: None,
                    }
                }
                Ok((lv_guardrails::Verdict::Mask { texts }, _)) => {
                    if let Some(Some(replaced)) = texts.into_iter().next() {
                        text = replaced;
                    }
                    TrialOutcome {
                        guardrail: name.clone(),
                        result: "masked".into(),
                        ms,
                        reason: None,
                        masked: Some(text.clone()),
                        let_through: None,
                    }
                }
                Err(e) => {
                    let let_through = g.config.on_error == lv_config::GuardrailOnError::Allow;
                    if !let_through {
                        through = false;
                    }
                    TrialOutcome {
                        guardrail: name.clone(),
                        result: "failed".into(),
                        ms,
                        reason: Some(e.describe()),
                        masked: None,
                        let_through: Some(let_through),
                    }
                }
            };
            trial.push(entry);
            if !through {
                break;
            }
        }
        allowed = Some(through);
    }
    ok(Resolution { guardrails, reasons, trial, allowed })
}

// ---------------------------------------------------------------------------------------------
// Attachments
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PolicyAttachBody")]
pub(crate) struct AttachBody {
    policy_id: Uuid,
    /// `instance` (every request; instance administrators), `key`, `team`, `project` or
    /// `organization` (their administrators), or `model` or `tag` (instance administrators).
    target_type: String,
    /// An id, a model group's name or a tag; `*` for the instance.
    target_id: String,
}

pub(crate) async fn list_attachments(p: Principal) -> ApiResult {
    may_read_some(&p)?;
    ok(PolicyAttachmentList { data: p.db()?.list_policy_attachments().await? })
}

pub(crate) async fn attach(State(st): St, p: Principal, Json(b): Json<AttachBody>) -> ApiResult {
    let s = p.db()?;
    let store = st.store.as_ref().ok_or_else(Problem::not_found)?;
    if store.policy(b.policy_id).await?.is_none() {
        return Err(Problem::invalid("there is no policy with that id"));
    }
    let (res, organization_id, team_id, target_id) = if b.target_type == "instance" {
        (Res::Instance, None, None, "*".to_string())
    } else {
        let (res, org, team) = place_of(s, &b.target_type, &b.target_id).await?;
        (res, org, team, b.target_id)
    };
    p.require("guardrails:write", "guardrails:read", res)?;
    let row = s
        .attach_policy(
            &p.actor(),
            &NewPolicyAttachment {
                policy_id: b.policy_id,
                target_type: b.target_type,
                target_id,
                organization_id,
                team_id,
            },
        )
        .await?;
    refreshed(&st).await;
    created(row)
}

pub(crate) async fn detach(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let row = s.policy_attachment(id).await?.ok_or_else(Problem::not_found)?;
    let res = if row.target_type == "instance" {
        Res::Instance
    } else {
        match place_of(s, &row.target_type, &row.target_id).await {
            Ok((res, _, _)) => res,
            Err(_) => match (row.organization_id, row.team_id) {
                (org, Some(team)) => Res::Team { org, team },
                (Some(org), None) => Res::Org(org),
                _ => Res::Instance,
            },
        }
    };
    p.require("guardrails:write", "guardrails:read", res)?;
    if !s.detach_policy(&p.actor(), id).await? {
        return Err(Problem::not_found());
    }
    refreshed(&st).await;
    no_content()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(n: i32, guardrails: &[&str], models: &[&str]) -> PolicyVersion {
        PolicyVersion {
            policy_id: Uuid::nil(),
            version: n,
            guardrails: guardrails.iter().map(|s| s.to_string()).collect(),
            exempt: vec![],
            conditions: PolicyConditions {
                models: models.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
            note: None,
            created_by: "test".into(),
            created_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn versions_compare_by_what_was_added_and_removed() {
        let c = compare_versions(version(1, &["pii", "secrets"], &["gpt-*"]), version(2, &["secrets", "words"], &[]));
        assert_eq!(c.guardrails_added, vec!["words"]);
        assert_eq!(c.guardrails_removed, vec!["pii"]);
        assert_eq!(c.conditions.len(), 1);
        assert_eq!(
            (c.conditions[0].field.as_str(), c.conditions[0].removed.clone()),
            ("models", vec!["gpt-*".to_string()])
        );
    }
}
