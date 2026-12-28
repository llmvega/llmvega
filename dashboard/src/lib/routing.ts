import type { Schemas } from "./api/client";

export type RoutingSettings = Schemas["RoutingSettings"];
export type Strategy = Schemas["RoutingStrategy"];

export const STRATEGIES: { value: Strategy; label: string; hint: string }[] = [
  { value: "simple-shuffle", label: "Shuffle by weight", hint: "At random, in proportion to each deployment's weight." },
  { value: "round-robin", label: "Round robin", hint: "Each deployment in turn." },
  { value: "least-busy", label: "Least busy", hint: "The one with the fewest requests in flight." },
  { value: "latency-based", label: "Quickest", hint: "Among the quickest by recent latency (time to the first token for streams)." },
  { value: "usage-based", label: "Most headroom", hint: "The one with the most of its requests and tokens a minute left." },
  { value: "cost-based", label: "Cheapest", hint: "The cheapest by its price per token; those without a known price only when none has one." },
];

export const ERROR_LABEL: Record<string, string> = {
  rate_limited: "Rate limited",
  timeout: "Timed out",
  api_connection_error: "Could not connect",
  service_unavailable: "Unavailable",
  internal_server_error: "Provider error",
  authentication_failed: "Credentials refused",
  permission_denied: "Not permitted",
  not_found: "Model not found",
};

/** The kinds of fallback list, each for a kind of failure. */
export const FALLBACK_KINDS = [
  { key: "fallbacks", label: "When a group fails", hint: "After its retries are used up, for any failure put down to the provider." },
  { key: "context_window_fallbacks", label: "When a request is too long", hint: "In place of the above, when every deployment's context window is too small." },
  { key: "content_policy_fallbacks", label: "When a provider refuses the content", hint: "In place of the above, when a provider turns a request down on content grounds." },
] as const;
export type FallbackKind = (typeof FALLBACK_KINDS)[number]["key"];

/** The routing settings as a form edits them: numbers as typed, lists as lists. */
export interface RoutingForm {
  strategy: Strategy;
  num_retries: string;
  retry_backoff_ms: string;
  max_backoff_ms: string;
  timeout_secs: string;
  stream_timeout_secs: string;
  allowed_fails: string;
  cooldown_secs: string;
  max_cooldown_secs: string;
  half_open_probes: string;
  max_fallbacks: string;
  latency_buffer_percent: string;
  enable_tag_filtering: boolean;
  queue_timeout_ms: string;
  /** Empty for no limit. */
  total_timeout_secs: string;
  /** Other names callers may use for a group; a hidden one is left out of the model list. */
  aliases: AliasRow[];
  /** Per error code, as typed; empty uses the general count. */
  retry_policy: Record<string, string>;
  allowed_fails_policy: Record<string, string>;
  fallbacks: { group: string; to: string[] }[];
  context_window_fallbacks: { group: string; to: string[] }[];
  content_policy_fallbacks: { group: string; to: string[] }[];
  default_fallbacks: string[];
}

export interface AliasRow {
  name: string;
  to: string;
  hidden: boolean;
}

/** The aliases as rows, whichever way each was written. */
export function aliasRows(map: RoutingSettings["model_group_alias"]): AliasRow[] {
  return Object.entries(map ?? {})
    .map(([name, v]) => {
      if (typeof v === "string") return { name, to: v, hidden: false };
      const t = (v ?? {}) as { model?: unknown; hidden?: unknown };
      return { name, to: typeof t.model === "string" ? t.model : "", hidden: t.hidden === true };
    })
    .sort((a, b) => a.name.localeCompare(b.name));
}

/** Rows back as the gateway takes them: a plain name, or `{model, hidden}` when hidden. */
export function aliasMap(rows: AliasRow[]): NonNullable<RoutingSettings["model_group_alias"]> {
  return Object.fromEntries(rows.map((r) => [r.name.trim(), r.hidden ? { model: r.to, hidden: true } : r.to]));
}

const text = (n: number) => String(n);
const trimZeros = (n: number) => String(Number(n.toFixed(3)));

function rows(map: Record<string, string[]> | undefined): { group: string; to: string[] }[] {
  return Object.entries(map ?? {}).map(([group, to]) => ({ group, to }));
}

function texts(map: Record<string, number> | undefined): Record<string, string> {
  return Object.fromEntries(Object.entries(map ?? {}).map(([k, v]) => [k, String(v)]));
}

export function formOf(s: RoutingSettings): RoutingForm {
  return {
    strategy: s.strategy,
    num_retries: text(s.num_retries),
    retry_backoff_ms: text(s.retry_backoff_ms),
    max_backoff_ms: text(s.max_backoff_ms),
    timeout_secs: trimZeros(s.timeout_ms / 1000),
    stream_timeout_secs: trimZeros(s.stream_timeout_ms / 1000),
    allowed_fails: text(s.allowed_fails),
    cooldown_secs: trimZeros(s.cooldown_secs),
    max_cooldown_secs: trimZeros(s.max_cooldown_secs),
    half_open_probes: text(s.half_open_probes),
    max_fallbacks: text(s.max_fallbacks),
    latency_buffer_percent: trimZeros(s.latency_buffer * 100),
    enable_tag_filtering: s.enable_tag_filtering,
    queue_timeout_ms: text(s.queue_timeout_ms),
    total_timeout_secs: s.total_timeout_ms ? trimZeros(s.total_timeout_ms / 1000) : "",
    aliases: aliasRows(s.model_group_alias),
    retry_policy: texts(s.retry_policy),
    allowed_fails_policy: texts(s.allowed_fails_policy),
    fallbacks: rows(s.fallbacks),
    context_window_fallbacks: rows(s.context_window_fallbacks),
    content_policy_fallbacks: rows(s.content_policy_fallbacks),
    default_fallbacks: s.default_fallbacks ?? [],
  };
}

const WHOLE = /^\d+$/;
const DECIMAL = /^\d+(\.\d+)?$/;

/** What is wrong with a form, by field. `groups` are the model groups there are. */
export function problems(f: RoutingForm, groups: string[]): Partial<Record<keyof RoutingForm, string>> {
  const out: Partial<Record<keyof RoutingForm, string>> = {};
  const whole = (k: keyof RoutingForm, min = 0) => {
    const v = f[k] as string;
    if (!WHOLE.test(v) || Number(v) < min) out[k] = min > 0 ? `A whole number, ${min} or more.` : "A whole number.";
  };
  const decimal = (k: keyof RoutingForm, min = 0) => {
    const v = f[k] as string;
    if (!DECIMAL.test(v) || Number(v) < min || (min > 0 && Number(v) === 0)) out[k] = "A number above 0.";
  };
  whole("num_retries");
  whole("retry_backoff_ms");
  whole("max_backoff_ms");
  if (!out.max_backoff_ms && !out.retry_backoff_ms && Number(f.max_backoff_ms) < Number(f.retry_backoff_ms)) out.max_backoff_ms = "At least the first wait.";
  decimal("timeout_secs", 0.001);
  decimal("stream_timeout_secs", 0.001);
  whole("allowed_fails");
  if (!DECIMAL.test(f.cooldown_secs)) out.cooldown_secs = "Seconds.";
  if (!DECIMAL.test(f.max_cooldown_secs)) out.max_cooldown_secs = "Seconds.";
  else if (!out.cooldown_secs && Number(f.max_cooldown_secs) < Number(f.cooldown_secs)) out.max_cooldown_secs = "At least the cooldown.";
  whole("half_open_probes", 1);
  whole("max_fallbacks");
  if (!DECIMAL.test(f.latency_buffer_percent) || Number(f.latency_buffer_percent) > 1000) out.latency_buffer_percent = "A percentage, 0 to 1000.";
  whole("queue_timeout_ms");
  if (f.total_timeout_secs !== "") decimal("total_timeout_secs", 0.001);
  for (const policy of ["retry_policy", "allowed_fails_policy"] as const) {
    if (Object.values(f[policy]).some((v) => v !== "" && !WHOLE.test(v))) out[policy] = "Whole numbers, or empty for the general count.";
  }
  for (const kind of FALLBACK_KINDS) {
    const list = f[kind.key];
    const seen = new Set<string>();
    for (const row of list) {
      if (!row.group) out[kind.key] = "Choose the group each list is for.";
      else if (seen.has(row.group)) out[kind.key] = `\`${row.group}\` has two lists.`;
      else if (row.to.length === 0) out[kind.key] = `Add where \`${row.group}\` falls back to.`;
      else if (row.to.includes(row.group)) out[kind.key] = `\`${row.group}\` cannot fall back to itself.`;
      else if (row.to.some((t) => !groups.includes(t))) out[kind.key] = `There is no group ${row.to.filter((t) => !groups.includes(t)).map((t) => `\`${t}\``).join(", ")}.`;
      seen.add(row.group);
    }
  }
  if (f.default_fallbacks.some((t) => !groups.includes(t))) out.default_fallbacks = "Only groups there are.";
  const names = new Set<string>();
  for (const a of f.aliases) {
    const name = a.name.trim();
    if (!name) out.aliases = "Give each alias a name.";
    else if (groups.includes(name)) out.aliases = `A model group is called \`${name}\` already.`;
    else if (names.has(name)) out.aliases = `\`${name}\` is there twice.`;
    else if (!a.to) out.aliases = `Choose the group \`${name}\` stands for.`;
    else if (!groups.includes(a.to)) out.aliases = `There is no group \`${a.to}\`.`;
    names.add(name);
  }
  return out;
}

function counts(map: Record<string, string>): Record<string, number> {
  return Object.fromEntries(Object.entries(map).filter(([, v]) => v !== "").map(([k, v]) => [k, Number(v)]));
}

function lists(list: { group: string; to: string[] }[]): Record<string, string[]> {
  return Object.fromEntries(list.filter((r) => r.group && r.to.length).map((r) => [r.group, r.to]));
}

/** The settings a valid form comes to. */
export function settingsOf(f: RoutingForm): RoutingSettings {
  return {
    strategy: f.strategy,
    num_retries: Number(f.num_retries),
    retry_backoff_ms: Number(f.retry_backoff_ms),
    max_backoff_ms: Number(f.max_backoff_ms),
    timeout_ms: Math.round(Number(f.timeout_secs) * 1000),
    stream_timeout_ms: Math.round(Number(f.stream_timeout_secs) * 1000),
    allowed_fails: Number(f.allowed_fails),
    cooldown_secs: Number(f.cooldown_secs),
    max_cooldown_secs: Number(f.max_cooldown_secs),
    half_open_probes: Number(f.half_open_probes),
    max_fallbacks: Number(f.max_fallbacks),
    latency_buffer: Number(f.latency_buffer_percent) / 100,
    enable_tag_filtering: f.enable_tag_filtering,
    queue_timeout_ms: Number(f.queue_timeout_ms),
    total_timeout_ms: f.total_timeout_secs === "" ? 0 : Math.round(Number(f.total_timeout_secs) * 1000),
    model_group_alias: aliasMap(f.aliases),
    retry_policy: counts(f.retry_policy),
    allowed_fails_policy: counts(f.allowed_fails_policy),
    fallbacks: lists(f.fallbacks),
    context_window_fallbacks: lists(f.context_window_fallbacks),
    content_policy_fallbacks: lists(f.content_policy_fallbacks),
    default_fallbacks: f.default_fallbacks,
  };
}

/** A value with its objects' keys in order, so that equal settings compare equal as text. */
function canonical(v: unknown): unknown {
  if (Array.isArray(v)) return v.map(canonical);
  if (v && typeof v === "object") return Object.fromEntries(Object.entries(v).sort(([x], [y]) => x.localeCompare(y)).map(([k, x]) => [k, canonical(x)]));
  return v;
}

function blank(k: string): unknown {
  if (k === "total_timeout_ms") return 0;
  return k === "default_fallbacks" ? [] : k.endsWith("fallbacks") || k.endsWith("policy") || k.endsWith("alias") ? {} : null;
}

/** The settings that differ between two, by name, for saying what saving would change. */
export function differences(a: RoutingSettings, b: RoutingSettings): string[] {
  const keys = [...new Set([...Object.keys(a), ...Object.keys(b)])];
  const same = (k: string) =>
    JSON.stringify(canonical((a as Record<string, unknown>)[k] ?? blank(k))) === JSON.stringify(canonical((b as Record<string, unknown>)[k] ?? blank(k)));
  return keys.filter((k) => !same(k)).sort();
}
