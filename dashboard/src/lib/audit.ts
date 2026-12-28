// The audit log: who changed what, and what changed.

import type { Schemas } from "./api/client";

export type AuditEntry = Schemas["AuditEntry"];

/** What audit entries are about, as they name it, with a label for each. */
export const OBJECT_TYPES: Record<string, string> = {
  key: "Key",
  user: "Person",
  team: "Team",
  project: "Project",
  organization: "Organization",
  customer: "Customer",
  invitation: "Invitation",
  role: "Role",
  role_binding: "Role given",
  group_binding: "Directory group",
  sso_provider: "Single sign-on",
  jwt_key_mapping: "Token mapping",
  model: "Model",
  team_model: "Team's model",
  credential: "Credential",
  price_override: "Price",
  budget: "Budget",
  budget_assignment: "Budget applied",
  rate_limit: "Rate limit",
  guardrail: "Guardrail",
  guardrail_attachment: "Guardrail attached",
  access_group: "Access group",
  tag: "Tag",
  log_destination: "Log destination",
  alert_rule: "Alert",
  cache: "Cached answers",
  cache_policy: "Cache policy",
  cache_settings: "Cache settings",
  policy: "Policy",
  policy_attachment: "Policy attached",
  router_settings: "Routing settings",
  instance: "Instance",
  model_group: "Model group settings",
  price_adjustment: "Discount or margin",
  mcp_server: "MCP server",
  object_permission: "Grant",
  prompt: "Prompt",
  search_tool: "Search tool",
  guardrail_submission: "Guardrail review",
  branding: "Branding",
};

/**
 * What an entry's thing was called when it changed, from what the entry recorded of it: its name,
 * or for a model its group and the provider's model. Absent when it recorded nothing to go by.
 */
export function snapshotName(type: string, before: unknown, after: unknown): string | undefined {
  const isObject = (v: unknown): v is Record<string, unknown> => !!v && typeof v === "object" && !Array.isArray(v);
  const s = isObject(after) ? after : isObject(before) ? before : undefined;
  if (!s) return undefined;
  const text = (k: string) => (typeof s[k] === "string" && (s[k] as string).trim() ? (s[k] as string) : undefined);
  if (type === "model" || type === "team_model") {
    const group = text("model_group") ?? text("name");
    const model = text("model");
    if (group && model) return `${group} · ${model}`;
  }
  return text("name") ?? text("display_name") ?? text("email");
}

/** Where the thing an entry is about has its own page, if it does. */
export function objectHref(type: string, id: string): string | undefined {
  switch (type) {
    case "key":
      return `/keys/${id}`;
    case "user":
      return `/users/${id}`;
    case "team":
      return `/teams/${id}`;
    case "organization":
      return `/organizations/${id}`;
    case "project":
      return `/projects/${id}`;
    case "customer":
      return `/customers/${id}`;
    case "budget":
      return `/budgets/${id}`;
    case "guardrail":
      return `/guardrails/${id}`;
    case "policy":
      return `/policies/${id}`;
    case "router_settings":
      return "/routing";
    case "cache_settings":
      return "/caching";
    default:
      return undefined;
  }
}

/** Who made a change: the master key, a person, or a key with no person behind it. */
export function actorOf(e: Pick<AuditEntry, "actor_type" | "actor_id">): { kind: "master" | "user" | "key" | "other"; id: string } {
  switch (e.actor_type) {
    case "master_key":
      return { kind: "master", id: e.actor_id };
    case "user":
      return { kind: "user", id: e.actor_id };
    case "key":
      return { kind: "key", id: e.actor_id };
    default:
      return { kind: "other", id: e.actor_id };
  }
}

export interface Change {
  field: string;
  before: unknown;
  after: unknown;
}

const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

/**
 * The fields a change touched. Objects are compared field by field; anything else (a value, a
 * list, or nothing at all) is one change, named by an empty field.
 */
export function changes(before: unknown, after: unknown): Change[] {
  const isObject = (v: unknown): v is Record<string, unknown> => !!v && typeof v === "object" && !Array.isArray(v);
  if (!isObject(before) && !isObject(after)) return same(before, after) ? [] : [{ field: "", before: before ?? null, after: after ?? null }];
  const b = isObject(before) ? before : {};
  const a = isObject(after) ? after : {};
  const fields = [...new Set([...Object.keys(b), ...Object.keys(a)])].sort();
  return fields
    .filter((f) => !same(b[f], a[f]))
    .map((field) => ({ field, before: field in b ? b[field] : undefined, after: field in a ? a[field] : undefined }));
}

/** A field's value, short enough for a table. */
export function shown(v: unknown): string {
  if (v === undefined) return "—";
  if (v === null) return "none";
  if (typeof v === "string") return v;
  return JSON.stringify(v);
}

/** The families of actions, for narrowing the log: `keys` covers `keys.create`, `keys.rotate` and the rest. */
export const ACTION_FAMILIES: { value: string; label: string }[] = [
  { value: "auth", label: "Signing in and passwords" },
  { value: "keys", label: "Keys" },
  { value: "users", label: "People" },
  { value: "invitations", label: "Invitations" },
  { value: "teams", label: "Teams" },
  { value: "teams.members", label: "Team members" },
  { value: "organizations", label: "Organizations" },
  { value: "organizations.members", label: "Organization members" },
  { value: "projects", label: "Projects" },
  { value: "customers", label: "Customers" },
  { value: "roles", label: "Roles" },
  { value: "role_bindings", label: "Roles given" },
  { value: "group_bindings", label: "Directory groups" },
  { value: "sso_providers", label: "Single sign-on" },
  { value: "models", label: "Models" },
  { value: "team_models", label: "Teams' models" },
  { value: "credentials", label: "Credentials" },
  { value: "price_overrides", label: "Prices" },
  { value: "budgets", label: "Budgets" },
  { value: "rate_limits", label: "Rate limits" },
  { value: "guardrails", label: "Guardrails" },
  { value: "guardrail_attachments", label: "Guardrails attached" },
  { value: "access_groups", label: "Access groups" },
  { value: "tags", label: "Tags" },
  { value: "log_destinations", label: "Log destinations" },
  { value: "log_exclusions", label: "Log exclusions" },
  { value: "alert_rules", label: "Alerts" },
  { value: "cache", label: "Cached answers" },
  { value: "cache_policies", label: "Cache policies" },
  { value: "cache_settings", label: "Cache settings" },
  { value: "policies", label: "Policies" },
  { value: "policy_attachments", label: "Policies attached" },
  { value: "router_settings", label: "Routing settings" },
];
