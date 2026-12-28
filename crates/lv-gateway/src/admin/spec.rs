//! The management API's OpenAPI 3.1 document, built from the same types the handlers use. A test
//! checks it against the routes in `mod.rs`, and `tests/admin.rs` calls every operation in it.

use axum::Json;
use lv_store::{
    AccessGroup, ApiKey, AuditEntry, Customer, Grant, GroupBinding, Invitation, JwtKeyMapping, Organization, Project,
    Role, RoleBinding, SsoProvider, Team, TeamModel, User,
};
use schemars::{JsonSchema, generate::SchemaSettings};
use serde::Serialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    ApiResult, Principal, access, alerts, branding, budgets, cache, guardrails, hub, identity, keys, logs, mcp, models,
    ok, policies, pricing, prompts, rate_limits, reporting, router, search_tools, settings, stored_models, tenancy,
    vector_stores,
};
use crate::{cli, session};

#[derive(Serialize, JsonSchema)]
struct PagedOf<T> {
    data: Vec<T>,
    next_cursor: Option<Uuid>,
    has_more: bool,
}

#[derive(Serialize, JsonSchema)]
struct ListOf<T> {
    data: Vec<T>,
}

/// A page of the request log, newest first.
#[derive(Serialize, JsonSchema)]
struct RequestPage {
    data: Vec<lv_store::RequestLog>,
    next_cursor: Option<String>,
    has_more: bool,
}

/// A recorded request, with what was sent and answered when kept and the caller may read them.
#[derive(Serialize, JsonSchema)]
struct RequestDetail {
    #[serde(flatten)]
    request: lv_store::RequestLog,
    request_body: Option<Value>,
    response_body: Option<Value>,
}

/// A report's rows and the time it covers.
#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ReportOf{T}")]
struct Report<T> {
    data: Vec<T>,
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
}

#[derive(Serialize, JsonSchema)]
struct AuditPage {
    data: Vec<AuditEntry>,
    next_before_id: Option<i64>,
    has_more: bool,
}

#[derive(Serialize, JsonSchema)]
struct BatchOutcome {
    index: usize,
    /// The item's own status; the request as a whole answers 200.
    status: u16,
    data: Option<Value>,
    code: Option<String>,
    detail: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct BatchResults {
    results: Vec<BatchOutcome>,
    succeeded: usize,
    failed: usize,
}

#[derive(Serialize, JsonSchema)]
struct Me {
    is_master: bool,
    user: Option<User>,
    key_id: Option<Uuid>,
    scopes: Vec<String>,
    grants: Vec<Grant>,
}

/// RFC 9457 problem details.
#[derive(Serialize, JsonSchema)]
struct ProblemDetails {
    r#type: String,
    title: String,
    status: u16,
    code: String,
    detail: String,
}

struct Builder {
    generator: schemars::SchemaGenerator,
    paths: Map<String, Value>,
}

impl Builder {
    /// Adds one operation. `Req` of `()` means no body; `Res` of `()` means `204`.
    fn op<Req: JsonSchema + 'static, Res: JsonSchema + 'static>(
        &mut self,
        method: &str,
        path: &str,
        permission: &str,
        summary: &str,
        query: &[&str],
    ) {
        let is_unit = |t: std::any::TypeId| t == std::any::TypeId::of::<()>();
        let mut parameters: Vec<Value> = path
            .split('{')
            .skip(1)
            .filter_map(|p| p.split('}').next())
            .map(|name| json!({"name": name, "in": "path", "required": true, "schema": {"type": "string"}}))
            .collect();
        parameters.extend(query.iter().map(|name| json!({"name": name, "in": "query", "schema": {"type": "string"}})));
        let (status, content) = if is_unit(std::any::TypeId::of::<Res>()) {
            ("204", json!({"description": "Done"}))
        } else {
            let schema = self.generator.subschema_for::<Res>();
            let code =
                if method == "post" && !summary.starts_with("Batch") && !path.contains(':') { "201" } else { "200" };
            (code, json!({"description": "Success", "content": {"application/json": {"schema": schema}}}))
        };
        let problem = self.generator.subschema_for::<ProblemDetails>();
        let error = json!({"description": "Error", "content": {"application/problem+json": {"schema": problem}}});
        let mut operation = json!({
            "summary": summary,
            "operationId": format!("{method}:{path}"),
            "parameters": parameters,
            "x-llmvega-permission": permission,
            "responses": {status: content, "default": error},
        });
        if !is_unit(std::any::TypeId::of::<Req>()) {
            let schema = self.generator.subschema_for::<Req>();
            operation["requestBody"] = json!({"required": true, "content": {"application/json": {"schema": schema}}});
        }
        let entry = self.paths.entry(path.to_string()).or_insert_with(|| json!({}));
        entry[method] = operation;
    }
}

const PAGE: &[&str] = &["limit", "cursor"];

/// The whole document. Each operation states the one permission it checks.
pub fn openapi() -> Value {
    let settings = SchemaSettings::draft2020_12().with(|s| s.definitions_path = "/components/schemas".into());
    let mut b = Builder { generator: settings.into_generator(), paths: Map::new() };

    b.op::<(), Value>("get", "/admin/v1/openapi.json", "(any admin key)", "This document", &[]);
    b.op::<(), Me>("get", "/admin/v1/me", "(any admin key)", "Who is calling, and what they hold", &[]);
    b.op::<(), ListOf<String>>(
        "get",
        "/admin/v1/permissions",
        "(any admin key)",
        "Every permission a role can hold",
        &[],
    );

    b.op::<(), ListOf<Role>>("get", "/admin/v1/roles", "(any admin key)", "List roles", &[]);
    b.op::<tenancy::RoleBody, Role>("post", "/admin/v1/roles", "roles:write", "Create a custom role", &[]);
    b.op::<tenancy::RolePatch, Role>("patch", "/admin/v1/roles/{id}", "roles:write", "Change a custom role", &[]);
    b.op::<(), ()>("delete", "/admin/v1/roles/{id}", "roles:write", "Delete an unbound custom role", &[]);
    b.op::<(), ListOf<RoleBinding>>(
        "get",
        "/admin/v1/role_bindings",
        "roles:read",
        "List role bindings",
        &["user_id", "scope_type", "scope_id"],
    );
    b.op::<tenancy::BindingBody, RoleBinding>(
        "post",
        "/admin/v1/role_bindings",
        "roles:write",
        "Bind a role at a scope",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/role_bindings/{id}", "roles:write", "Remove a role binding", &[]);

    b.op::<(), PagedOf<Organization>>(
        "get",
        "/admin/v1/organizations",
        "organizations:read",
        "List organizations",
        PAGE,
    );
    b.op::<tenancy::OrgBody, Organization>(
        "post",
        "/admin/v1/organizations",
        "organizations:write",
        "Create an organization",
        &[],
    );
    b.op::<(), Organization>("get", "/admin/v1/organizations/{id}", "organizations:read", "Get an organization", &[]);
    b.op::<tenancy::PatchBody, Organization>(
        "patch",
        "/admin/v1/organizations/{id}",
        "organizations:write",
        "Change an organization",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/organizations/{id}",
        "organizations:write",
        "Delete an empty organization",
        &[],
    );
    b.op::<(), ListOf<User>>("get", "/admin/v1/organizations/{id}/members", "organizations:read", "List members", &[]);
    b.op::<tenancy::MemberBody, ()>(
        "post",
        "/admin/v1/organizations/{id}/members",
        "organizations.members:write",
        "Add a member",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/organizations/{id}/members/{user_id}",
        "organizations.members:write",
        "Remove a member",
        &[],
    );

    b.op::<(), PagedOf<Team>>(
        "get",
        "/admin/v1/teams",
        "teams:read",
        "List teams",
        &["organization_id", "limit", "cursor"],
    );
    b.op::<tenancy::TeamBody, Team>("post", "/admin/v1/teams", "teams:write", "Create a team", &[]);
    b.op::<(), Team>("get", "/admin/v1/teams/{id}", "teams:read", "Get a team", &[]);
    b.op::<tenancy::PatchBody, Team>("patch", "/admin/v1/teams/{id}", "teams:write", "Change a team", &[]);
    b.op::<(), ()>("delete", "/admin/v1/teams/{id}", "teams:write", "Delete an empty team", &[]);
    b.op::<(), ListOf<User>>("get", "/admin/v1/teams/{id}/members", "teams:read", "List members", &[]);
    b.op::<tenancy::MemberBody, ()>("post", "/admin/v1/teams/{id}/members", "teams.members:write", "Add a member", &[]);
    b.op::<tenancy::BatchMembers, BatchResults>(
        "post",
        "/admin/v1/teams/{id}/members:batchAdd",
        "teams.members:write",
        "Batch add members",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/teams/{id}/members/{user_id}", "teams.members:write", "Remove a member", &[]);

    b.op::<(), PagedOf<Project>>(
        "get",
        "/admin/v1/projects",
        "projects:read",
        "List projects",
        &["team_id", "limit", "cursor"],
    );
    b.op::<tenancy::ProjectBody, Project>("post", "/admin/v1/projects", "projects:write", "Create a project", &[]);
    b.op::<(), Project>("get", "/admin/v1/projects/{id}", "projects:read", "Get a project", &[]);
    b.op::<tenancy::PatchBody, Project>("patch", "/admin/v1/projects/{id}", "projects:write", "Change a project", &[]);
    b.op::<(), ()>("delete", "/admin/v1/projects/{id}", "projects:write", "Delete a project with no keys", &[]);

    b.op::<(), Value>("get", "/admin/v1/teams/available", "(any admin key)", "Teams you could join", &[]);
    b.op::<(), ()>("post", "/admin/v1/teams/{id}/members:join", "teams.members:write", "Join an open team", &[]);
    b.op::<(), PagedOf<TeamModel>>(
        "get",
        "/admin/v1/teams/{id}/models",
        "models:read",
        "List the models a team brought itself",
        PAGE,
    );
    b.op::<models::TeamModelBody, TeamModel>(
        "post",
        "/admin/v1/teams/{id}/models",
        "models:write",
        "Add a model with the team's own credentials",
        &[],
    );
    b.op::<(), TeamModel>("get", "/admin/v1/teams/{id}/models/{model_id}", "models:read", "Get a team's model", &[]);
    b.op::<models::TeamModelPatchBody, TeamModel>(
        "patch",
        "/admin/v1/teams/{id}/models/{model_id}",
        "models:write",
        "Change a team's model",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/teams/{id}/models/{model_id}", "models:write", "Remove a team's model", &[]);
    b.op::<(), ListOf<models::ModelSetting>>(
        "get",
        "/admin/v1/models",
        "models:read",
        "Every deployment's settings",
        &[],
    );
    b.op::<(), ListOf<stored_models::ProviderInfo>>(
        "get",
        "/admin/v1/providers",
        "models:read",
        "The providers models can use",
        &[],
    );
    b.op::<(), PagedOf<stored_models::CredentialView>>(
        "get",
        "/admin/v1/credentials",
        "models:read",
        "Named provider credentials, without their values",
        PAGE,
    );
    b.op::<stored_models::CredentialBody, stored_models::CredentialView>(
        "post",
        "/admin/v1/credentials",
        "models:write",
        "Add a named credential",
        &[],
    );
    b.op::<(), stored_models::CredentialView>(
        "get",
        "/admin/v1/credentials/{id}",
        "models:read",
        "Get a credential",
        &[],
    );
    b.op::<stored_models::CredentialPatchBody, stored_models::CredentialView>(
        "patch",
        "/admin/v1/credentials/{id}",
        "models:write",
        "Change a credential; the models using it follow at once",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/credentials/{id}", "models:write", "Delete a credential no model uses", &[]);
    b.op::<(), PagedOf<stored_models::StoredModelView>>(
        "get",
        "/admin/v1/stored_models",
        "models:read",
        "Models added here rather than in the config file",
        PAGE,
    );
    b.op::<stored_models::StoredModelBody, stored_models::StoredModelView>(
        "post",
        "/admin/v1/stored_models",
        "models:write",
        "Add a model; every instance routes to it at once",
        &[],
    );
    b.op::<(), stored_models::GroupSettingsList>(
        "get",
        "/admin/v1/model_group_settings",
        "models:read",
        "Settings of model groups added here, and the configuration file's group names",
        &[],
    );
    b.op::<stored_models::GroupSettingsBody, lv_store::ModelGroupSettings>(
        "put",
        "/admin/v1/model_group_settings",
        "models:write",
        "Set a group's description and cache policy; what is left out is cleared",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/model_group_settings", "models:write", "Remove a group's settings", &["name"]);
    b.op::<stored_models::StoredModelBody, stored_models::TestResult>(
        "post",
        "/admin/v1/stored_models:test",
        "models:write",
        "Call a model with these settings once, without saving it",
        &[],
    );
    b.op::<(), stored_models::StoredModelView>(
        "get",
        "/admin/v1/stored_models/{id}",
        "models:read",
        "Get a model added here",
        &[],
    );
    b.op::<stored_models::StoredModelPatchBody, stored_models::StoredModelView>(
        "patch",
        "/admin/v1/stored_models/{id}",
        "models:write",
        "Change a model added here",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/stored_models/{id}", "models:write", "Remove a model added here", &[]);
    b.op::<(), stored_models::StoredModelView>(
        "post",
        "/admin/v1/stored_models/{id}:block",
        "models:write",
        "Stop routing to a model added here",
        &[],
    );
    b.op::<(), stored_models::StoredModelView>(
        "post",
        "/admin/v1/stored_models/{id}:unblock",
        "models:write",
        "Route to it again",
        &[],
    );
    b.op::<(), stored_models::TestResult>(
        "post",
        "/admin/v1/stored_models/{id}:test",
        "models:write",
        "Call a model added here once, as a health check would",
        &[],
    );
    b.op::<(), ListOf<models::ConfigGroup>>(
        "get",
        "/admin/v1/model_access_groups",
        "models:read",
        "Access groups declared in the config file",
        &[],
    );

    b.op::<(), PagedOf<lv_store::Budget>>("get", "/admin/v1/budgets", "budgets:read", "List budgets", PAGE);
    b.op::<budgets::BudgetBody, lv_store::Budget>("post", "/admin/v1/budgets", "budgets:write", "Create a budget", &[]);
    b.op::<(), lv_store::Budget>("get", "/admin/v1/budgets/{id}", "budgets:read", "Get a budget", &[]);
    b.op::<budgets::BudgetPatchBody, lv_store::Budget>(
        "patch",
        "/admin/v1/budgets/{id}",
        "budgets:write",
        "Change a budget",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/budgets/{id}", "budgets:write", "Delete an unused budget", &[]);
    b.op::<(), ListOf<lv_store::BudgetAssignment>>(
        "get",
        "/admin/v1/budgets/{id}/assignments",
        "budgets:read",
        "What a budget applies to, and its spend",
        &[],
    );
    b.op::<budgets::AssignBody, lv_store::BudgetAssignment>(
        "post",
        "/admin/v1/budgets/{id}/assignments",
        "budgets:write",
        "Apply a budget to something",
        &[],
    );
    b.op::<(), ListOf<budgets::AssignmentWithBudget>>(
        "get",
        "/admin/v1/budget_assignments",
        "budgets:read",
        "Every budget applied to one entity, with each budget",
        &["entity_type", "entity_id", "organization_id"],
    );
    b.op::<(), ()>("delete", "/admin/v1/budget_assignments/{id}", "budgets:write", "Stop applying a budget", &[]);
    b.op::<(), lv_store::BudgetAssignment>(
        "post",
        "/admin/v1/budget_assignments/{id}/reset",
        "budgets:write",
        "Start a window over now",
        &[],
    );
    b.op::<(), PagedOf<lv_store::RateLimit>>(
        "get",
        "/admin/v1/rate_limits",
        "rate_limits:read",
        "List rate limits",
        &["entity_type", "entity_id", "organization_id", "kind", "limit", "cursor"],
    );
    b.op::<rate_limits::LimitBody, lv_store::RateLimit>(
        "post",
        "/admin/v1/rate_limits",
        "rate_limits:write",
        "Set a rate limit",
        &[],
    );
    b.op::<(), lv_store::RateLimit>("get", "/admin/v1/rate_limits/{id}", "rate_limits:read", "Get a rate limit", &[]);
    b.op::<rate_limits::LimitValues, lv_store::RateLimit>(
        "patch",
        "/admin/v1/rate_limits/{id}",
        "rate_limits:write",
        "Replace a rate limit's values",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/rate_limits/{id}", "rate_limits:write", "Remove a rate limit", &[]);
    b.op::<(), crate::rate_limits::LimitUsage>(
        "get",
        "/admin/v1/rate_limits/{id}/usage",
        "rate_limits:read",
        "How much of a limit is in use now, read without counting",
        &["session_id"],
    );
    b.op::<reporting::ErasureBody, lv_store::Erased>(
        "post",
        "/admin/v1/requests:erase",
        "requests:delete",
        "Erase one key's, person's, organization's or end user's requests, with what was said in them, and their stored responses. Cannot be undone",
        &[],
    );
    b.op::<lv_store::UsageQuery, lv_store::UsageReport>(
        "post",
        "/admin/v1/usage:query",
        "usage:read",
        "Total usage by day, group and filter",
        &[],
    );
    b.op::<(), RequestPage>(
        "get",
        "/admin/v1/requests",
        "requests:read",
        "List recorded requests, newest first",
        &[
            "limit",
            "cursor",
            "from",
            "to",
            "key_id",
            "user_id",
            "team_id",
            "project_id",
            "organization_id",
            "end_user",
            "session_id",
            "model",
            "provider",
            "status",
            "tag",
            "error_code",
            "body_contains",
        ],
    );
    b.op::<(), RequestDetail>(
        "get",
        "/admin/v1/requests/{id}",
        "requests:read",
        "Get a recorded request; its bodies need requests.bodies:read",
        &[],
    );
    const REPORT: &[&str] = &[
        "from",
        "to",
        "key_id",
        "user_id",
        "team_id",
        "project_id",
        "organization_id",
        "end_user",
        "session_id",
        "model",
        "provider",
        "status",
        "tag",
        "error_code",
    ];
    b.op::<(), Report<lv_store::CacheStats>>(
        "get",
        "/admin/v1/metrics/cache",
        "requests:read",
        "Hits, and the tokens and cost they spared, by model group. The last day by default, 31 at most",
        REPORT,
    );
    b.op::<(), Value>(
        "get",
        "/admin/v1/cache/settings",
        "cache:read",
        "How the response cache is set up, with credentials hidden, and whether by the configuration file or at run time",
        &[],
    );
    b.op::<Value, Value>(
        "put",
        "/admin/v1/cache/settings",
        "cache:write",
        "Replaces the configuration file's cache settings on every instance, once the backend they name has been opened and tried. The body is the `cache` section's form",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/cache/settings",
        "cache:write",
        "Goes back to the configuration file's cache settings on every instance",
        &[],
    );
    b.op::<Value, Value>(
        "post",
        "/admin/v1/cache/settings/test",
        "cache:write",
        "Writes, reads back and removes an entry: in the backend in use, or, given settings in the body, in the backend they name, without saving them",
        &[],
    );
    b.op::<(), Value>("get", "/admin/v1/cache/ping", "cache:read", "Whether the response cache's backend answers", &[]);
    b.op::<(), Value>(
        "get",
        "/admin/v1/cache/redis/info",
        "cache:read",
        "Facts about the Redis behind the response cache",
        &[],
    );
    b.op::<cache::DeleteBody, Value>(
        "post",
        "/admin/v1/cache/delete",
        "cache:write",
        "Removes cached responses by key, or a team's or key's whole namespace",
        &[],
    );
    b.op::<(), Value>("post", "/admin/v1/cache/flushall", "cache:write", "Removes every cached response", &[]);
    b.op::<(), Value>(
        "get",
        "/admin/v1/guardrails",
        "guardrails:read",
        "Guardrails from the configuration file and those added here, with credentials hidden, and whether each is being skipped while it fails",
        &[],
    );
    b.op::<Value, Value>(
        "post",
        "/admin/v1/guardrails",
        "guardrails:write",
        "Adds a guardrail: a service speaking the guardrail webhook contract. Instance administrators only",
        &[],
    );
    b.op::<(), Value>(
        "get",
        "/admin/v1/guardrails/catalog",
        "guardrails:read",
        "The kinds of guardrail (built in, or a service behind the webhook contract) and how each is set up, for choosing one",
        &[],
    );
    b.op::<(), Value>("get", "/admin/v1/guardrails/{id}", "guardrails:read", "Get a guardrail", &[]);
    b.op::<Value, Value>(
        "put",
        "/admin/v1/guardrails/{id}",
        "guardrails:write",
        "Replaces a guardrail's settings; its name stays",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/guardrails/{id}",
        "guardrails:write",
        "Removes a guardrail and its attachments",
        &[],
    );
    b.op::<guardrails::TestBody, Value>(
        "post",
        "/admin/v1/guardrails/{id}/test",
        "guardrails:write",
        "Sends one text to a guardrail and says what it answered and how long it took",
        &[],
    );
    b.op::<(), Value>(
        "get",
        "/admin/v1/guardrail_attachments",
        "guardrails:read",
        "What guardrails are attached to, that this caller may see",
        &[],
    );
    b.op::<guardrails::AttachBody, lv_store::GuardrailAttachment>(
        "post",
        "/admin/v1/guardrail_attachments",
        "guardrails:write",
        "Attaches a guardrail to a key, team, project or organization (by their administrators), or a model or tag (instance administrators)",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/guardrail_attachments/{id}", "guardrails:write", "Detaches a guardrail", &[]);
    b.op::<guardrails::SubmitBody, lv_store::GuardrailSubmission>(
        "post",
        "/admin/v1/guardrail_submissions",
        "guardrails:write",
        "Asks for a guardrail of a team's own, by the team's administrators. It waits for an instance administrator, and applies only where the team attaches it",
        &[],
    );
    b.op::<(), guardrails::SubmissionList>(
        "get",
        "/admin/v1/guardrail_submissions",
        "guardrails:read",
        "Teams' guardrail submissions this caller may see, newest first",
        &["pending"],
    );
    b.op::<(), lv_store::GuardrailSubmission>(
        "get",
        "/admin/v1/guardrail_submissions/{id}",
        "guardrails:read",
        "One submission",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/guardrail_submissions/{id}",
        "guardrails:write",
        "Withdraws a waiting submission, by its team",
        &[],
    );
    b.op::<guardrails::DecisionBody, lv_store::GuardrailSubmission>(
        "post",
        "/admin/v1/guardrail_submissions/{id}/approve",
        "guardrails:write",
        "Adds the guardrail a submission asks for and attaches it to the team. Instance administrators only",
        &[],
    );
    b.op::<guardrails::DecisionBody, lv_store::GuardrailSubmission>(
        "post",
        "/admin/v1/guardrail_submissions/{id}/decline",
        "guardrails:write",
        "Turns a submission down, saying why. Instance administrators only",
        &[],
    );
    b.op::<(), Report<lv_store::GuardrailStats>>(
        "get",
        "/admin/v1/metrics/guardrails",
        "requests:read",
        "What each guardrail did to the requests this caller may see: checks, blocks, masks, failures, skips and time taken. The last day by default, 31 at most",
        REPORT,
    );
    b.op::<(), policies::PolicyList>(
        "get",
        "/admin/v1/policies",
        "guardrails:read",
        "Every policy, with its live version, the guardrails it comes to with what it inherits, and how many places it is attached that this caller may see",
        &[],
    );
    b.op::<policies::CreateBody, policies::PolicyView>(
        "post",
        "/admin/v1/policies",
        "guardrails:write",
        "Makes a policy with its first version, live at once. Instance administrators only",
        &[],
    );
    b.op::<(), policies::PolicyView>("get", "/admin/v1/policies/{id}", "guardrails:read", "Get a policy", &[]);
    b.op::<policies::UpdateBody, policies::PolicyView>(
        "patch",
        "/admin/v1/policies/{id}",
        "guardrails:write",
        "Changes a policy's description or the policy it builds on",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/policies/{id}",
        "guardrails:write",
        "Removes a policy with its versions and attachments; not one others build on",
        &[],
    );
    b.op::<(), policies::PolicyVersionList>(
        "get",
        "/admin/v1/policies/{id}/versions",
        "guardrails:read",
        "A policy's versions, newest first",
        &[],
    );
    b.op::<policies::AddVersionBody, lv_store::PolicyVersion>(
        "post",
        "/admin/v1/policies/{id}/versions",
        "guardrails:write",
        "Saves a new version after the newest, live at once with `publish`",
        &[],
    );
    b.op::<(), lv_store::PolicyVersion>(
        "get",
        "/admin/v1/policies/{id}/versions/{version}",
        "guardrails:read",
        "One version of a policy",
        &[],
    );
    b.op::<policies::PublishBody, policies::PolicyView>(
        "put",
        "/admin/v1/policies/{id}/live_version",
        "guardrails:write",
        "Makes a version live: a newer one to publish it, an older one to roll back",
        &[],
    );
    b.op::<(), policies::PolicyComparison>(
        "get",
        "/admin/v1/policies/{id}/compare",
        "guardrails:read",
        "What differs between two versions: guardrails, exemptions and conditions added and removed",
        &["from", "to"],
    );
    b.op::<(), policies::PolicyImpactView>(
        "get",
        "/admin/v1/policies/{id}/impact",
        "guardrails:read",
        "How many recorded requests a version (the live one by default) would have reached through the policy's attachments. Instance administrators who may read requests",
        &["days", "version"],
    );
    b.op::<policies::ResolveBody, policies::Resolution>(
        "post",
        "/admin/v1/policies:resolve",
        "guardrails:read",
        "Which guardrails apply to a request like the one described, and why; given a text, runs those that look before the call over it in turn",
        &[],
    );
    b.op::<(), policies::PolicyAttachmentList>(
        "get",
        "/admin/v1/policy_attachments",
        "guardrails:read",
        "Where policies are attached, that this caller may see",
        &[],
    );
    b.op::<policies::AttachBody, lv_store::PolicyAttachment>(
        "post",
        "/admin/v1/policy_attachments",
        "guardrails:write",
        "Attaches a policy to the instance, a model or a tag (instance administrators), or a key, team, project or organization (their administrators)",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/policy_attachments/{id}", "guardrails:write", "Detaches a policy", &[]);
    b.op::<(), router::RouterSettingsView>(
        "get",
        "/admin/v1/router/settings",
        "models:read",
        "The routing settings in use, whether from the configuration file or saved while running, the file's own, and the model groups fallbacks can name",
        &[],
    );
    b.op::<router::RouterSettings, router::RouterSettingsView>(
        "put",
        "/admin/v1/router/settings",
        "deployments:write",
        "Replaces the routing settings on every instance, checked as the file's are: strategy, retries, cooldowns, fallbacks, default timeouts. Health checks and the seed stay the file's",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/router/settings",
        "deployments:write",
        "Goes back to the configuration file's routing settings on every instance",
        &[],
    );
    b.op::<(), branding::BrandingView>(
        "get",
        "/admin/v1/branding",
        "roles:read",
        "The dashboard's name, logo and colour, and who last changed them; the sign-in options carry them too, for anyone",
        &[],
    );
    b.op::<branding::Branding, branding::BrandingView>(
        "put",
        "/admin/v1/branding",
        "roles:write",
        "Replaces the dashboard's name, logo (PNG, JPEG or WebP, at most 256 KiB) and colour, for everyone and on the sign-in page",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/branding", "roles:write", "Goes back to the dashboard's default look", &[]);
    b.op::<(), settings::EffectiveConfig>(
        "get",
        "/admin/v1/config",
        "audit:read",
        "The configuration file as written, with references kept and secrets hidden, what was saved while running on top of it, and whether mail can be sent",
        &[],
    );
    b.op::<(), ListOf<mcp::McpServerView>>(
        "get",
        "/admin/v1/mcp_servers",
        "mcp_servers:read",
        "MCP servers: the configuration file's (to instance readers) and those added here; headers are named, never shown",
        &[],
    );
    b.op::<mcp::McpServerBody, mcp::McpServerView>(
        "post",
        "/admin/v1/mcp_servers",
        "mcp_servers:write",
        "Adds an MCP server reached over streamable HTTP, shared (instance administrators) or an organization's own; its headers are sealed",
        &[],
    );
    b.op::<(), mcp::McpServerView>("get", "/admin/v1/mcp_servers/{id}", "mcp_servers:read", "Get an MCP server", &[]);
    b.op::<mcp::McpServerBody, mcp::McpServerView>(
        "put",
        "/admin/v1/mcp_servers/{id}",
        "mcp_servers:write",
        "Replaces an MCP server's settings; headers left out are kept, `{}` removes them; grants follow a rename",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/mcp_servers/{id}",
        "mcp_servers:write",
        "Deletes an MCP server and every grant of it",
        &[],
    );
    b.op::<(), Value>(
        "get",
        "/admin/v1/mcp_servers/{id}/tools",
        "mcp_servers:read",
        "The tools an MCP server offers now (by its id or name), less those it is not allowed to offer",
        &[],
    );
    b.op::<mcp::TryToolBody, Value>(
        "post",
        "/admin/v1/mcp_servers/{id}/tools/call",
        "mcp_servers:write",
        "Calls one of a server's tools, to see that it works: its result or its error, and how long it took",
        &[],
    );
    b.op::<(), ListOf<lv_store::ObjectPermission>>(
        "get",
        "/admin/v1/object_permissions",
        "mcp_servers:read",
        "Grants of MCP servers (and their tools) and search tools to keys, users, teams, projects and organizations",
        &["object_type", "object_id", "subject_type", "subject_id"],
    );
    b.op::<mcp::GrantBody, lv_store::ObjectPermission>(
        "post",
        "/admin/v1/object_permissions",
        "mcp_servers:write",
        "Grants an MCP server (or some of its tools) or a search tool to a key, team, project or organization (their administrators) or a user (instance administrators); search tools need search_tools:write",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/object_permissions/{id}", "mcp_servers:write", "Takes a grant back", &[]);
    b.op::<(), ListOf<search_tools::SearchToolView>>(
        "get",
        "/admin/v1/search_tools",
        "search_tools:read",
        "Search tools: the configuration file's (to instance readers) and those added here; keys are never shown",
        &[],
    );
    b.op::<search_tools::SearchToolBody, search_tools::SearchToolView>(
        "post",
        "/admin/v1/search_tools",
        "search_tools:write",
        "Adds a search tool (Perplexity, Tavily, Exa, Brave, Google programmable search, Serper or SearXNG), shared (instance administrators) or an organization's own; its key is sealed",
        &[],
    );
    b.op::<(), search_tools::SearchToolView>(
        "get",
        "/admin/v1/search_tools/{id}",
        "search_tools:read",
        "Get a search tool",
        &[],
    );
    b.op::<search_tools::SearchToolBody, search_tools::SearchToolView>(
        "put",
        "/admin/v1/search_tools/{id}",
        "search_tools:write",
        "Replaces a search tool's settings; a key left out is kept, `\"\"` removes it; grants follow a rename",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/search_tools/{id}",
        "search_tools:write",
        "Deletes a search tool and every grant of it",
        &[],
    );
    b.op::<Value, Value>(
        "post",
        "/admin/v1/search_tools/{id}/search",
        "search_tools:write",
        "Searches with a tool (by its id or name) to see that it works, unrecorded: its results or its error, and how long it took",
        &[],
    );
    b.op::<(), vector_stores::VectorStorePage<lv_store::VectorStore>>(
        "get",
        "/admin/v1/vector_stores",
        "vector_stores:read",
        "Vector stores the caller may see, whoever made them, newest first; narrowed to one owner when asked",
        &["limit", "cursor", "organization_id", "team_id", "project_id", "user_id", "key_id"],
    );
    b.op::<(), lv_store::VectorStore>(
        "get",
        "/admin/v1/vector_stores/{id}",
        "vector_stores:read",
        "Get a vector store, with its owner and file counts",
        &[],
    );
    b.op::<vector_stores::VectorStorePatch, lv_store::VectorStore>(
        "patch",
        "/admin/v1/vector_stores/{id}",
        "vector_stores:write",
        "Renames a vector store",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/vector_stores/{id}",
        "vector_stores:write",
        "Deletes a vector store with its chunks (the files themselves are kept)",
        &[],
    );
    b.op::<(), vector_stores::VectorStorePage<lv_store::VectorStoreFile>>(
        "get",
        "/admin/v1/vector_stores/{id}/files",
        "vector_stores:read",
        "A vector store's files, newest first, with how each was read",
        &["limit", "cursor", "status"],
    );
    b.op::<Value, Value>(
        "post",
        "/admin/v1/vector_stores/{id}/search",
        "vector_stores:write",
        "Searches a vector store as /v1 does, to see what it finds; the query is embedded as the caller and recorded against them",
        &[],
    );
    b.op::<(), ListOf<prompts::PromptView>>(
        "get",
        "/admin/v1/prompts",
        "prompts:read",
        "Prompts: the configuration file's and those made here (shared, an organization's or a team's)",
        &[],
    );
    b.op::<prompts::PromptBody, prompts::PromptView>(
        "post",
        "/admin/v1/prompts",
        "prompts:write",
        "Makes a prompt, shared (instance administrators), an organization's or a team's, with its first version live",
        &[],
    );
    b.op::<(), prompts::PromptView>(
        "get",
        "/admin/v1/prompts/{id}",
        "prompts:read",
        "A prompt (by its id, or the configuration file's by its name) with its live version",
        &[],
    );
    b.op::<prompts::DescribeBody, prompts::PromptView>(
        "patch",
        "/admin/v1/prompts/{id}",
        "prompts:write",
        "Changes a prompt's description; its messages change by adding a version",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/prompts/{id}",
        "prompts:write",
        "Deletes a prompt and every version of it",
        &[],
    );
    b.op::<(), ListOf<prompts::VersionView>>(
        "get",
        "/admin/v1/prompts/{id}/versions",
        "prompts:read",
        "Every version of a prompt, newest first",
        &[],
    );
    b.op::<prompts::VersionBody, prompts::PromptView>(
        "post",
        "/admin/v1/prompts/{id}/versions",
        "prompts:write",
        "Adds the next version of a prompt, live unless `live` is false",
        &[],
    );
    b.op::<(), prompts::VersionView>(
        "get",
        "/admin/v1/prompts/{id}/versions/{version}",
        "prompts:read",
        "One version of a prompt",
        &[],
    );
    b.op::<prompts::LiveBody, prompts::PromptView>(
        "post",
        "/admin/v1/prompts/{id}/live",
        "prompts:write",
        "Makes a version live: a newer one to publish it, an older one to go back to it",
        &[],
    );
    b.op::<prompts::RenderBody, prompts::Rendered>(
        "post",
        "/admin/v1/prompts/{id}/render",
        "prompts:read",
        "What a prompt's messages become with the given variables, or which variables are missing",
        &[],
    );
    b.op::<(), hub::Hub>(
        "get",
        "/admin/v1/model_hub",
        "(session)",
        "The models callers can name, with what they support and cost",
        &[],
    );
    b.op::<(), hub::Hub>(
        "get",
        "/public/model_hub",
        "(public)",
        "The model hub for anyone, when `model_hub.public` is on; 404 otherwise",
        &[],
    );
    b.op::<hub::PreviewBody, hub::Preview>(
        "post",
        "/admin/v1/debug/transform",
        "models:read",
        "The request each deployment of a model would be sent for a chat request, built but not sent, with credentials hidden",
        &[],
    );
    b.op::<settings::EmailTestBody, settings::EmailTestResult>(
        "post",
        "/admin/v1/email/test",
        "alerts:write",
        "Sends one test message to check the mail settings, and says how it went",
        &[],
    );
    b.op::<(), Value>(
        "get",
        "/admin/v1/alert_rules",
        "alerts:read",
        "Who is mailed about what: the configuration file's rules and those set up here",
        &[],
    );
    b.op::<alerts::RuleBody, lv_store::AlertRule>(
        "post",
        "/admin/v1/alert_rules",
        "alerts:write",
        "Adds an email alert rule. Instance administrators only, and only when email is configured",
        &[],
    );
    b.op::<(), lv_store::AlertRule>("get", "/admin/v1/alert_rules/{id}", "alerts:read", "Get an alert rule", &[]);
    b.op::<alerts::RuleBody, lv_store::AlertRule>(
        "put",
        "/admin/v1/alert_rules/{id}",
        "alerts:write",
        "Replaces an alert rule",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/alert_rules/{id}",
        "alerts:write",
        "Removes an alert rule and what it had been told",
        &[],
    );
    b.op::<(), Value>(
        "post",
        "/admin/v1/alert_rules/{id}/test",
        "alerts:write",
        "Mails a rule's addresses a test message and says how each went",
        &[],
    );
    b.op::<(), Value>(
        "get",
        "/admin/v1/alerts",
        "alerts:read",
        "Alerts sent or failed in the last 30 days, newest first; `kind` narrows them",
        &["kind", "limit", "cursor"],
    );
    b.op::<(), Value>(
        "get",
        "/admin/v1/log_destinations",
        "logs:read",
        "Where request logs go: the configuration file's destinations and those set up here, with credentials hidden, and how each is doing",
        &[],
    );
    b.op::<logs::DestinationBody, Value>(
        "post",
        "/admin/v1/log_destinations",
        "logs:write",
        "Adds a destination for every request, or for an organization's or a team's. A tenant's must be at an address in `exports.allowed_destinations`, and S3 needs keys of its own",
        &[],
    );
    b.op::<(), Value>("get", "/admin/v1/log_destinations/{id}", "logs:read", "Get a log destination", &[]);
    b.op::<logs::DestinationBody, Value>(
        "put",
        "/admin/v1/log_destinations/{id}",
        "logs:write",
        "Replaces a log destination's settings, keeping its owner and its place in what is waiting to be sent",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/log_destinations/{id}",
        "logs:write",
        "Removes a log destination and what was waiting to be sent to it",
        &[],
    );
    b.op::<(), Value>(
        "post",
        "/admin/v1/log_destinations/{id}/test",
        "logs:write",
        "Sends one made-up request, marked `test`, and says whether it was taken",
        &[],
    );
    b.op::<(), Value>(
        "get",
        "/admin/v1/log_exclusions",
        "logs:read",
        "Keys and teams whose requests are exported nowhere",
        &[],
    );
    b.op::<(), ()>(
        "put",
        "/admin/v1/log_exclusions/{kind}/{id}",
        "logs:write",
        "Leaves a key's (`key`) or a team's (`team`) requests out of every export. Instance administrators only",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/log_exclusions/{kind}/{id}",
        "logs:write",
        "Lets a key's or a team's requests be exported again",
        &[],
    );
    b.op::<(), Value>(
        "get",
        "/admin/v1/keys/{id}/log_destinations",
        "logs:read",
        "Which of the destinations this caller can see a key's requests reach",
        &[],
    );
    b.op::<(), Value>(
        "post",
        "/admin/v1/keys/{id}/log_destinations/test",
        "logs:write",
        "Tests every destination a key's requests reach that this caller can change",
        &[],
    );
    b.op::<(), Vec<lv_store::CachePolicy>>("get", "/admin/v1/cache/policies", "cache:read", "List cache policies", &[]);
    b.op::<(), lv_store::CachePolicy>(
        "get",
        "/admin/v1/cache/policies/{scope_type}/{scope_id}",
        "cache:read",
        "Get a team's or project's cache policy",
        &[],
    );
    b.op::<cache::PolicyBody, lv_store::CachePolicy>(
        "put",
        "/admin/v1/cache/policies/{scope_type}/{scope_id}",
        "cache:write",
        "Set a team's or project's cache policy. A project's takes precedence over its team's, and a team's over a model's",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/cache/policies/{scope_type}/{scope_id}",
        "cache:write",
        "Remove a team's or project's cache policy",
        &[],
    );
    b.op::<(), Report<lv_store::ErrorSummary>>(
        "get",
        "/admin/v1/errors",
        "requests:read",
        "How requests failed, by day, code and deployment. The last day by default, 31 at most",
        REPORT,
    );
    b.op::<(), Report<lv_store::ModelMetrics>>(
        "get",
        "/admin/v1/metrics/models",
        "requests:read",
        "Latency, time to first token, failures and throughput per deployment",
        REPORT,
    );
    b.op::<(), Report<lv_store::RequestLog>>(
        "get",
        "/admin/v1/metrics/models/slow",
        "requests:read",
        "The slowest requests, with `at_least_ms` and `limit`",
        &[REPORT, &["at_least_ms", "limit"]].concat(),
    );
    b.op::<(), lv_store::SessionSummary>(
        "get",
        "/admin/v1/sessions/{id}",
        "requests:read",
        "Total what a session did",
        &[],
    );
    b.op::<(), PagedOf<lv_store::Tag>>("get", "/admin/v1/tags", "tags:read", "List registered tags", PAGE);
    b.op::<reporting::TagBody, lv_store::Tag>("post", "/admin/v1/tags", "tags:write", "Register a tag", &[]);
    b.op::<(), lv_store::Tag>("get", "/admin/v1/tags/{id}", "tags:read", "Get a tag and its last 30 days", &[]);
    b.op::<reporting::TagPatch, lv_store::Tag>("patch", "/admin/v1/tags/{id}", "tags:write", "Change a tag", &[]);
    b.op::<(), ()>("delete", "/admin/v1/tags/{id}", "tags:write", "Remove a tag from the registry", &[]);
    b.op::<reporting::ExportBody, lv_store::Export>(
        "post",
        "/admin/v1/exports",
        "usage:read",
        "Start an export of usage, requests, or costs in the FinOps FOCUS 1.4 format (`focus`, csv)",
        &[],
    );
    b.op::<(), lv_store::Export>("get", "/admin/v1/exports/{id}", "usage:read", "See how an export is doing", &[]);
    b.op::<(), ()>("get", "/admin/v1/exports/{id}/download", "usage:read", "Download a finished export", &[]);
    b.op::<(), pricing::PricingSummary>("get", "/admin/v1/pricing", "models:read", "Where prices come from", &[]);
    b.op::<(), Value>(
        "get",
        "/admin/v1/pricing/lookup",
        "models:read",
        "The price of a provider's model",
        &["provider", "model"],
    );
    b.op::<pricing::Calculate, pricing::Calculated>(
        "post",
        "/admin/v1/pricing/calculate",
        "models:read",
        "What a given usage would cost",
        &[],
    );
    b.op::<(), ListOf<lv_store::PriceOverride>>(
        "get",
        "/admin/v1/pricing/overrides",
        "models:read",
        "Prices set at runtime",
        &[],
    );
    b.op::<pricing::OverrideBody, lv_store::PriceOverride>(
        "put",
        "/admin/v1/pricing/overrides",
        "models:write",
        "Set a model's prices",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/pricing/overrides",
        "models:write",
        "Go back to the catalog's prices",
        &["provider", "model"],
    );

    b.op::<(), pricing::Adjustments>(
        "get",
        "/admin/v1/pricing/adjustments",
        "models:read",
        "Discounts and margins, set while running and in the configuration file",
        &[],
    );
    b.op::<pricing::AdjustmentBody, lv_store::PriceAdjustment>(
        "put",
        "/admin/v1/pricing/adjustments",
        "models:write",
        "Set a provider's discount or margin",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/pricing/adjustments",
        "models:write",
        "Go back to the configuration file's discount and margin",
        &["provider"],
    );

    b.op::<(), PagedOf<GroupBinding>>("get", "/admin/v1/group_bindings", "roles:read", "List group bindings", PAGE);
    b.op::<identity::GroupBindingBody, GroupBinding>(
        "post",
        "/admin/v1/group_bindings",
        "roles:write",
        "Give a provider's group a role or team",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/group_bindings/{id}", "roles:write", "Remove a group binding", &[]);
    b.op::<(), PagedOf<JwtKeyMapping>>("get", "/admin/v1/jwt_key_mappings", "keys:read", "List token mappings", PAGE);
    b.op::<identity::JwtMappingBody, JwtKeyMapping>(
        "post",
        "/admin/v1/jwt_key_mappings",
        "keys:write",
        "Make a token's subject act as a key",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/jwt_key_mappings/{id}", "keys:write", "Remove a token mapping", &[]);
    b.op::<(), ListOf<SsoProvider>>("get", "/admin/v1/sso_providers", "roles:read", "List sign-on providers", &[]);
    b.op::<identity::SsoBody, SsoProvider>(
        "post",
        "/admin/v1/sso_providers",
        "roles:write",
        "Add a sign-on provider",
        &[],
    );
    b.op::<(), SsoProvider>("get", "/admin/v1/sso_providers/{id}", "roles:read", "Get a sign-on provider", &[]);
    b.op::<identity::SsoPatchBody, SsoProvider>(
        "patch",
        "/admin/v1/sso_providers/{id}",
        "roles:write",
        "Change a sign-on provider",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/sso_providers/{id}", "roles:write", "Remove a sign-on provider", &[]);

    b.op::<(), PagedOf<User>>("get", "/admin/v1/users", "users:read", "List users", &["q", "limit", "cursor"]);
    b.op::<tenancy::UserBody, User>("post", "/admin/v1/users", "users:write", "Create a user", &[]);
    b.op::<tenancy::BatchUsers, BatchResults>(
        "post",
        "/admin/v1/users:batchCreate",
        "users:write",
        "Batch create users",
        &[],
    );
    b.op::<(), User>("get", "/admin/v1/users/{id}", "users:read", "Get a user", &[]);
    b.op::<tenancy::UserPatchBody, User>("patch", "/admin/v1/users/{id}", "users:write", "Change a user", &[]);
    b.op::<(), ()>("delete", "/admin/v1/users/{id}", "users:write", "Delete a user with no keys", &[]);
    b.op::<(), tenancy::Memberships>(
        "get",
        "/admin/v1/users/{id}/memberships",
        "users:read",
        "The organizations and teams a user belongs to, as far as the caller may read them",
        &[],
    );

    b.op::<(), PagedOf<Customer>>(
        "get",
        "/admin/v1/customers",
        "customers:read",
        "List customers",
        &["organization_id", "limit", "cursor"],
    );
    b.op::<tenancy::CustomerBody, Customer>("post", "/admin/v1/customers", "customers:write", "Create a customer", &[]);
    b.op::<(), Customer>("get", "/admin/v1/customers/{id}", "customers:read", "Get a customer", &[]);
    b.op::<tenancy::PatchBody, Customer>(
        "patch",
        "/admin/v1/customers/{id}",
        "customers:write",
        "Change a customer",
        &[],
    );
    b.op::<(), ()>("delete", "/admin/v1/customers/{id}", "customers:write", "Delete a customer", &[]);

    b.op::<(), PagedOf<ApiKey>>(
        "get",
        "/admin/v1/keys",
        "keys:read",
        "List keys",
        &[
            "team_id",
            "user_id",
            "project_id",
            "organization_id",
            "name",
            "q",
            "prefix",
            "include_deleted",
            "sort",
            "order",
            "limit",
            "cursor",
        ],
    );
    b.op::<(), ListOf<String>>("get", "/admin/v1/keys/names", "keys:read", "The names of keys you can see", &[]);
    b.op::<keys::CreateKey, keys::KeyWithSecret>(
        "post",
        "/admin/v1/keys",
        "keys:write",
        "Create a key; its secret is shown once",
        &[],
    );
    b.op::<keys::BatchUpdate, BatchResults>(
        "post",
        "/admin/v1/keys:batchUpdate",
        "keys:write",
        "Batch update keys",
        &[],
    );
    b.op::<(), ApiKey>("get", "/admin/v1/keys/{id}", "keys:read", "Get a key", &[]);
    b.op::<keys::UpdateKey, ApiKey>("patch", "/admin/v1/keys/{id}", "keys:write", "Change a key", &[]);
    b.op::<(), ()>("delete", "/admin/v1/keys/{id}", "keys:write", "Delete a key", &[]);
    b.op::<keys::RotateBody, keys::KeyWithSecret>(
        "post",
        "/admin/v1/keys/{id}:rotate",
        "keys:write",
        "Replace a key's secret",
        &[],
    );
    b.op::<(), ApiKey>("post", "/admin/v1/keys/{id}:block", "keys:write", "Block a key", &[]);
    b.op::<(), ApiKey>("post", "/admin/v1/keys/{id}:unblock", "keys:write", "Unblock a key", &[]);

    b.op::<(), PagedOf<Invitation>>("get", "/admin/v1/invitations", "invitations:write", "List invitations", PAGE);
    b.op::<access::InvitationBody, access::InvitationWithToken>(
        "post",
        "/admin/v1/invitations",
        "invitations:write",
        "Invite someone; the token is shown once",
        &[],
    );
    b.op::<(), Invitation>("get", "/admin/v1/invitations/{id}", "invitations:write", "Get an invitation", &[]);
    b.op::<(), ()>("delete", "/admin/v1/invitations/{id}", "invitations:write", "Revoke an invitation", &[]);
    b.op::<(), access::ResetToken>(
        "post",
        "/admin/v1/users/{id}/password_resets",
        "roles:write",
        "Issue a single-use password reset",
        &[],
    );

    b.op::<(), PagedOf<AccessGroup>>(
        "get",
        "/admin/v1/access_groups",
        "access_groups:read",
        "List access groups",
        &["organization_id", "limit", "cursor"],
    );
    b.op::<access::GroupBody, AccessGroup>(
        "post",
        "/admin/v1/access_groups",
        "access_groups:write",
        "Create an access group",
        &[],
    );
    b.op::<(), AccessGroup>("get", "/admin/v1/access_groups/{id}", "access_groups:read", "Get an access group", &[]);
    b.op::<access::GroupPatch, AccessGroup>(
        "patch",
        "/admin/v1/access_groups/{id}",
        "access_groups:write",
        "Change an access group",
        &[],
    );
    b.op::<(), ()>(
        "delete",
        "/admin/v1/access_groups/{id}",
        "access_groups:write",
        "Delete an unreferenced access group",
        &[],
    );

    b.op::<(), session::SignInOptions>("get", "/auth/providers", "(public)", "How users can sign in", &[]);
    b.op::<session::LoginBody, session::SignedIn>("post", "/auth/login", "(public)", "Sign in with a password", &[]);
    b.op::<(), ()>("post", "/auth/logout", "(session)", "End this session", &[]);
    b.op::<(), session::SessionInfo>(
        "get",
        "/auth/session",
        "(session)",
        "The current session and its CSRF token",
        &[],
    );
    b.op::<session::PasswordChange, ()>("post", "/auth/password", "(session)", "Change your password", &[]);
    b.op::<session::PasswordReset, ()>(
        "post",
        "/auth/password/reset",
        "(reset token)",
        "Set a password with a reset token",
        &[],
    );
    b.op::<session::ForgotPassword, ()>(
        "post",
        "/auth/password/forgot",
        "(public)",
        "Mail a password reset; answers the same whether or not the account exists",
        &[],
    );
    b.op::<(), cli::CliStarted>("post", "/auth/cli/start", "(public)", "Begin a command-line sign-in", &[]);
    b.op::<(), ()>("get", "/auth/cli/verify", "(public)", "The page where a person approves it", &["user_code"]);
    b.op::<(), ()>("post", "/auth/cli/approve", "(session)", "Approve it (a form from that page)", &[]);
    b.op::<cli::TokenRequest, cli::CliKey>("post", "/auth/cli/token", "(device code)", "Collect the key", &[]);
    b.op::<(), session::InvitationInfo>(
        "get",
        "/auth/invitations/{token}",
        "(invitation token)",
        "What an invitation offers",
        &[],
    );
    b.op::<session::AcceptInvitation, session::SignedIn>(
        "post",
        "/auth/invitations/{token}/accept",
        "(invitation token)",
        "Accept an invitation",
        &[],
    );
    b.op::<(), ()>(
        "get",
        "/auth/sso/{id}/start",
        "(public)",
        "Begin single sign-on (redirects to the provider)",
        &["return_to"],
    );
    b.op::<(), ()>(
        "get",
        "/auth/sso/{id}/callback",
        "(public)",
        "Finish single sign-on (redirected from the provider)",
        &["code", "state"],
    );

    b.op::<(), AuditPage>(
        "get",
        "/admin/v1/audit",
        "audit:read",
        "Read the audit log, newest first",
        &["object_type", "object_id", "actor_id", "action", "from", "to", "before_id", "limit"],
    );
    b.op::<(), AuditEntry>("get", "/admin/v1/audit/{id}", "audit:read", "Read one audit entry", &[]);
    b.op::<(), super::health::InstanceStatus>(
        "get",
        "/admin/v1/status",
        "models:read",
        "How the instance that answers is doing: the services it uses, its records of requests, and its log deliveries",
        &[],
    );
    b.op::<(), super::health::DeploymentHealthList>(
        "get",
        "/admin/v1/deployments/health",
        "models:read",
        "Deployment health",
        &[],
    );
    b.op::<(), super::health::HealthHistory>(
        "get",
        "/admin/v1/deployments/health/history",
        "models:read",
        "A deployment's health checks, kept a week",
        &["deployment", "hours"],
    );
    b.op::<(), super::health::InstanceList>(
        "get",
        "/admin/v1/instances",
        "models:read",
        "Every instance heard from in the last day",
        &[],
    );
    b.op::<(), super::health::InstanceView>(
        "post",
        "/admin/v1/instances/{id}:drain",
        "deployments:write",
        "Stop an instance saying it is ready, so a load balancer sends it nothing new; it still answers what reaches it",
        &[],
    );
    b.op::<(), super::health::InstanceView>(
        "post",
        "/admin/v1/instances/{id}:resume",
        "deployments:write",
        "Let a drained instance say it is ready again",
        &[],
    );
    b.op::<(), super::health::DeploymentHealthList>(
        "post",
        "/admin/v1/deployments/health:check",
        "deployments:write",
        "Probe every deployment now",
        &[],
    );

    let schemas = b.generator.take_definitions(true);
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "LLMVega management API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Every management POST accepts `Idempotency-Key`. Single-resource reads return an `ETag`; PATCH, DELETE and key actions accept `If-Match` and answer 412 if the resource has changed.",
        },
        "paths": b.paths,
        "components": {
            "schemas": schemas,
            "securitySchemes": {"bearer": {"type": "http", "scheme": "bearer"}},
        },
        "security": [{"bearer": []}],
    })
}

pub(crate) async fn serve(_p: Principal) -> ApiResult {
    ok(Json(openapi()).0)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// Every route in `mod.rs` is documented, and everything documented is routed.
    #[test]
    fn document_lists_exactly_the_routes() {
        let source = include_str!("mod.rs");
        let routed: BTreeSet<String> = source
            .split("\"/admin/v1")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .map(|p| format!("/admin/v1{p}"))
            .collect();
        let spec = openapi();
        let documented: BTreeSet<String> = spec["paths"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|p| p.starts_with("/admin/"))
            // `{id}:rotate` and friends are served by the `{id}` route.
            .map(|p| {
                p.replace("{id}:rotate", "{id}")
                    .replace("{id}:block", "{id}")
                    .replace("{id}:unblock", "{id}")
                    .replace("{id}:test", "{id}")
                    .replace("{id}:drain", "{id}")
                    .replace("{id}:resume", "{id}")
            })
            .collect();
        assert_eq!(routed, documented);
    }

    #[test]
    fn every_reference_resolves() {
        let spec = openapi();
        let text = spec.to_string();
        let schemas = spec["components"]["schemas"].as_object().unwrap();
        assert!(schemas.contains_key("ApiKey") && schemas.contains_key("ProblemDetails"));
        for part in text.split("#/components/schemas/").skip(1) {
            let name = part.split('"').next().unwrap();
            assert!(schemas.contains_key(name), "dangling reference to {name}");
        }
    }
}
