// The request log: what can narrow it, and how a recorded request reads.

import type { Schemas } from "./api/client";

export type RequestLog = Schemas["RequestLog"];

/** What the request log can be narrowed by, besides time, with the kind of thing each names. */
export const LOG_FILTERS = [
  { name: "key_id", label: "Key", kind: "key" },
  { name: "user_id", label: "Person", kind: "user" },
  { name: "team_id", label: "Team", kind: "team" },
  { name: "project_id", label: "Project", kind: "project" },
  { name: "organization_id", label: "Organization", kind: "organization" },
  { name: "end_user", label: "Customer", kind: "customer" },
  { name: "session_id", label: "Session", kind: "session" },
  { name: "model", label: "Model", kind: "model" },
  { name: "provider", label: "Provider", kind: "provider" },
  { name: "tag", label: "Tag", kind: "tag" },
  { name: "error_code", label: "Error code", kind: "error_code" },
  { name: "status", label: "Outcome", kind: "status" },
] as const;
export type LogFilterName = (typeof LOG_FILTERS)[number]["name"];

export const OUTCOMES: Record<string, string> = {
  success: "Succeeded",
  error: "Failed",
  client_disconnected: "Caller left",
};

export const WINDOWS = [
  { value: "1h", label: "Last hour", ms: 3_600_000 },
  { value: "24h", label: "Last 24 hours", ms: 86_400_000 },
  { value: "7d", label: "Last 7 days", ms: 7 * 86_400_000 },
  { value: "30d", label: "Last 30 days", ms: 30 * 86_400_000 },
  { value: "all", label: "Any time", ms: null },
] as const;
export type LogWindow = (typeof WINDOWS)[number]["value"];

export function isWindow(v: string | null): v is LogWindow {
  return WINDOWS.some((w) => w.value === v);
}

/** When a window starts, or `undefined` for any time. It runs to now, so new requests keep arriving. */
export function windowStart(window: LogWindow, now = new Date()): string | undefined {
  const ms = WINDOWS.find((w) => w.value === window)?.ms;
  return ms == null ? undefined : new Date(now.getTime() - ms).toISOString();
}

/** The filters named in the address, as the API's query takes them. */
export function logFilters(params: URLSearchParams): Partial<Record<LogFilterName, string>> {
  const out: Partial<Record<LogFilterName, string>> = {};
  for (const f of LOG_FILTERS) {
    const v = params.get(f.name)?.trim();
    if (v) out[f.name] = v;
  }
  return out;
}

/** How long a request took, end to end. */
export function durationMs(r: Pick<RequestLog, "started_at" | "ended_at">): number {
  return Math.max(0, new Date(r.ended_at).getTime() - new Date(r.started_at).getTime());
}

/** How long until the first token was written, for a stream that wrote one. */
export function firstTokenMs(r: Pick<RequestLog, "started_at" | "first_token_at">): number | null {
  if (!r.first_token_at) return null;
  return Math.max(0, new Date(r.first_token_at).getTime() - new Date(r.started_at).getTime());
}

/** "850 ms", "2.3 s", "1 min 5 s". */
export function millis(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms)) return "—";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(ms < 10_000 ? 2 : 1)} s`;
  const minutes = Math.floor(ms / 60_000);
  const seconds = Math.round((ms % 60_000) / 1000);
  return seconds ? `${minutes} min ${seconds} s` : `${minutes} min`;
}

/** What a guardrail made of a request, as the log keeps it (`lv_guardrails::Outcome`). */
export interface GuardrailOutcome {
  guardrail: string;
  phase: string;
  /** `allowed`, `blocked`, `masked`, `skipped` (its breaker was open) or `failed`. */
  result: string;
  ms: number;
  /** For a failure: whether the request went on anyway. */
  let_through?: boolean;
  cached?: boolean;
  reason?: string;
}

/** The guardrails a request passed through; anything not shaped like one is left out. */
export function guardrailOutcomes(raw: unknown): GuardrailOutcome[] {
  if (!Array.isArray(raw)) return [];
  return raw.filter(
    (g): g is GuardrailOutcome =>
      !!g && typeof g === "object" && typeof g.guardrail === "string" && typeof g.phase === "string" && typeof g.result === "string" && typeof g.ms === "number",
  );
}

export const PHASES: Record<string, string> = {
  pre_call: "Before the call",
  during_call: "During the call",
  post_call: "On the answer",
};

const COST_PARTS: [string, string][] = [
  ["input", "Input"],
  ["output", "Output"],
  ["cache_read", "Cache read"],
  ["cache_write", "Cache write"],
  ["reasoning", "Reasoning"],
  ["media", "Images, audio and video"],
  ["tools", "Tools"],
  ["adjustment", "Margins and discounts"],
];

/** What reading the prompt from the provider's cache saved, against its input price. */
export function promptCacheSaved(raw: unknown): number {
  if (!raw || typeof raw !== "object") return 0;
  const saved = Number((raw as Record<string, unknown>).cache_saved ?? 0);
  return Number.isFinite(saved) ? saved : 0;
}

/** What a request's cost was made of, leaving out what came to nothing. */
export function costParts(raw: unknown): { label: string; amount: number }[] {
  if (!raw || typeof raw !== "object") return [];
  const parts = raw as Record<string, unknown>;
  return COST_PARTS.map(([field, label]) => ({ label, amount: Number(parts[field] ?? 0) })).filter((p) => Number.isFinite(p.amount) && p.amount !== 0);
}
