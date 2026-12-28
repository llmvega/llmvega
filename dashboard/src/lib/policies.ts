import type { Schemas } from "./api/client";

export type Policy = Schemas["PolicyView"];
export type PolicyVersion = Schemas["PolicyVersion"];
export type Conditions = Schemas["PolicyConditions"];
export type Reason = Schemas["Reason"];

export const CALL_TYPE_LABEL: Record<string, string> = {
  chat: "Chat",
  completion: "Text completion",
  embedding: "Embeddings",
  rerank: "Rerank",
  messages: "Messages (Anthropic style)",
  responses: "Responses",
  compaction: "Compaction",
  gemini: "Gemini style",
  mcp_call: "MCP tool calls",
};

/** What a policy, or a guardrail, can be attached to. */
export const TARGET_LABEL: Record<string, string> = {
  instance: "Every request",
  key: "Key",
  team: "Team",
  project: "Project",
  organization: "Organization",
  model: "Model",
  tag: "Tag",
};

/** When a policy applies, besides where it is attached, in words. */
export function describeConditions(c: Conditions | null | undefined): string {
  const parts: string[] = [];
  if (c?.models?.length) parts.push(`for ${c.models.join(", ")}`);
  if (c?.tags?.length) parts.push(`tagged ${c.tags.join(" or ")}`);
  if (c?.call_types?.length) parts.push(`${c.call_types.map((t) => CALL_TYPE_LABEL[t] ?? t).join(", ")} only`);
  return parts.length ? `Requests ${parts.join(", ")}` : "Any request";
}

/** Why a guardrail applies, in words, given names for what it is attached to. */
export function describeReason(r: Reason, nameOf: (type: string, id: string) => string = (_, id) => id): string {
  const where = r.target_type === "instance" ? "every request" : r.target_type ? `${TARGET_LABEL[r.target_type]?.toLowerCase() ?? r.target_type} ${nameOf(r.target_type, r.target_id ?? "")}` : "";
  switch (r.source) {
    case "default_on":
      return "On for every request";
    case "model":
      return "Set for this model";
    case "attachment":
      return `Attached to the ${where}`;
    case "policy":
      return `Policy ${r.policy} (version ${r.version}), attached to ${r.target_type === "instance" ? where : `the ${where}`}`;
    case "request":
      return "Asked for by the request";
    default:
      return r.source;
  }
}

/** A list without blanks or repeats, in the order given. */
export function tidy(list: string[]): string[] {
  return [...new Set(list.map((s) => s.trim()).filter(Boolean))];
}

/** Whether two versions hold the same guardrails, exemptions and conditions. */
export function sameVersion(a: Pick<PolicyVersion, "guardrails" | "exempt" | "conditions">, b: Pick<PolicyVersion, "guardrails" | "exempt" | "conditions">): boolean {
  const sorted = (l?: string[] | null) => [...(l ?? [])].sort().join("\n");
  const c = (x: Conditions | null | undefined) => [sorted(x?.models), sorted(x?.tags), sorted(x?.call_types)].join("|");
  return sorted(a.guardrails) === sorted(b.guardrails) && sorted(a.exempt) === sorted(b.exempt) && c(a.conditions) === c(b.conditions);
}
