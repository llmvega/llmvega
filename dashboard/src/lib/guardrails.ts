/**
 * Guardrails as the API shows them, and turning a form's values into what it takes. The guardrail
 * routes answer in the configuration file's own form, so their shape is written out here.
 */

export const PHASES = ["pre_call", "during_call", "post_call", "logging_only"] as const;
export type Phase = (typeof PHASES)[number];

export const PHASE_LABEL: Record<Phase, string> = {
  pre_call: "Before the call",
  during_call: "Alongside the call",
  post_call: "On the answer",
  logging_only: "Only in what is logged",
};

export const PHASE_HINT: Record<Phase, string> = {
  pre_call: "Can block a request or mask what is sent. Adds its time before the model is called.",
  during_call: "Runs while the model answers and cancels the call if it blocks. Adds nothing when quicker than the model.",
  post_call: "Looks at the answer before it is returned, a window at a time for streams.",
  logging_only: "Never refuses anything: masks what it finds in the prompts and answers kept with request logs and sent to log destinations, for every request. Built-in checks only.",
};

export const PII_ENTITIES = ["email", "phone", "credit_card", "iban", "us_ssn", "ip_address"] as const;
export const PII_LABEL: Record<string, string> = {
  email: "Email addresses",
  phone: "Phone numbers",
  credit_card: "Card numbers",
  iban: "Bank account numbers (IBAN)",
  us_ssn: "US social security numbers",
  ip_address: "IP addresses",
};

export type Action = "block" | "mask";

export interface BuiltinSettings {
  pii?: { entities?: string[]; action?: Action } | null;
  secrets?: { action?: Action } | null;
  keywords?: { words: string[]; case_sensitive?: boolean; action?: Action } | null;
  tools?: { allow?: string[]; deny?: string[] } | null;
}

/** A guardrail as listed: its settings with credentials hidden, where it came from, and its state. */
export interface Guardrail {
  id: string;
  name: string;
  /** `file` (the configuration file) or `api` (added here). */
  source: "file" | "api";
  enabled?: boolean;
  kind?: "builtin" | "webhook";
  phases?: Phase[];
  default_on?: boolean;
  models?: string[];
  url?: string;
  headers?: Record<string, string>;
  signing_secret?: string | null;
  timeout_ms?: number;
  on_error?: "allow" | "block";
  cache_ttl_secs?: number;
  stream_mode?: "cut_off" | "hold";
  stream_window_chars?: number;
  breaker_failures?: number;
  breaker_window_secs?: number;
  breaker_cooldown_secs?: number;
  builtin?: BuiltinSettings | null;
  breaker_open?: boolean;
  /** Set when the stored settings cannot be read (a key missing from `secrets`). */
  error?: string;
}

export interface GuardrailAttachment {
  id: string;
  guardrail: string;
  target_type: string;
  target_id: string;
  organization_id?: string | null;
  team_id?: string | null;
  created_by: string;
  created_at: string;
}

/** What a test check answered. */
export interface TestResult {
  verdict?: { action: "allow" } | { action: "block"; reason?: string | null } | { action: "mask"; texts: (string | null)[] };
  cached?: boolean;
  error?: string;
  on_error?: "allow" | "block";
  ms: number;
}

export const HIDDEN = "(hidden)";

/** What a guardrail checks for, in a few words. */
export function describeGuardrail(g: Pick<Guardrail, "kind" | "builtin" | "url">): string {
  if (g.kind === "builtin") {
    const b = g.builtin ?? {};
    const parts: string[] = [];
    if (b.pii) parts.push(`personal data (${(b.pii.entities?.length ? b.pii.entities : PII_ENTITIES).length} kinds), ${b.pii.action ?? "mask"}`);
    if (b.secrets) parts.push(`secrets, ${b.secrets.action ?? "block"}`);
    if (b.keywords) parts.push(`${b.keywords.words.length} ${b.keywords.words.length === 1 ? "word" : "words"}, ${b.keywords.action ?? "block"}`);
    if (b.tools) parts.push(`tools (${[b.tools.allow?.length ? `${b.tools.allow.length} allowed` : "", b.tools.deny?.length ? `${b.tools.deny.length} denied` : ""].filter(Boolean).join(", ") || "any"})`);
    return parts.length ? `Built in: ${parts.join("; ")}` : "Built in";
  }
  return g.url ? `Service at ${g.url}` : "A service";
}

/** Where a guardrail applies by itself, before any attachment. */
export function describeReach(g: Pick<Guardrail, "default_on" | "models">): string {
  if (g.default_on) return "Every request";
  if (g.models?.length) return `Requests for ${g.models.join(", ")}`;
  return "Where attached";
}

/** The values a guardrail form edits. Numbers are kept as text while typed. */
export interface GuardrailForm {
  name: string;
  kind: "builtin" | "webhook";
  enabled: boolean;
  phases: Phase[];
  default_on: boolean;
  models: string[];
  stream_mode: "cut_off" | "hold";
  // Built in.
  pii: boolean;
  pii_entities: string[];
  pii_action: Action;
  secrets: boolean;
  secrets_action: Action;
  keywords: boolean;
  keyword_words: string[];
  keyword_case_sensitive: boolean;
  keyword_action: Action;
  tools: boolean;
  tools_allow: string[];
  tools_deny: string[];
  // A service.
  url: string;
  /** Header names, with values typed again: they are never shown. */
  headers: { name: string; value: string }[];
  /** Whether checks are signed; the secret is typed again on every save, since it is never shown. */
  sign: boolean;
  signing_secret: string;
  timeout_ms: string;
  on_error: "allow" | "block";
  cache_ttl_secs: string;
}

export function emptyForm(): GuardrailForm {
  return {
    name: "",
    kind: "builtin",
    enabled: true,
    phases: ["pre_call"],
    default_on: false,
    models: [],
    stream_mode: "cut_off",
    pii: true,
    pii_entities: [...PII_ENTITIES],
    pii_action: "mask",
    secrets: false,
    secrets_action: "block",
    keywords: false,
    keyword_words: [],
    keyword_case_sensitive: false,
    keyword_action: "block",
    tools: false,
    tools_allow: [],
    tools_deny: [],
    url: "",
    headers: [],
    sign: false,
    signing_secret: "",
    timeout_ms: "300",
    on_error: "allow",
    cache_ttl_secs: "60",
  };
}

/** A form filled from a guardrail as shown. Its secrets are not shown, so they start empty. */
export function formOf(g: Guardrail): GuardrailForm {
  const base = emptyForm();
  const b = g.builtin ?? {};
  return {
    ...base,
    name: g.name,
    kind: g.kind ?? "webhook",
    enabled: g.enabled ?? true,
    phases: g.phases?.length ? g.phases : base.phases,
    default_on: !!g.default_on,
    models: g.models ?? [],
    stream_mode: g.stream_mode ?? "cut_off",
    pii: !!b.pii,
    pii_entities: b.pii?.entities?.length ? b.pii.entities : [...PII_ENTITIES],
    pii_action: b.pii?.action ?? "mask",
    secrets: !!b.secrets,
    secrets_action: b.secrets?.action ?? "block",
    keywords: !!b.keywords,
    keyword_words: b.keywords?.words ?? [],
    keyword_case_sensitive: !!b.keywords?.case_sensitive,
    keyword_action: b.keywords?.action ?? "block",
    tools: !!b.tools,
    tools_allow: b.tools?.allow ?? [],
    tools_deny: b.tools?.deny ?? [],
    url: g.url && !g.url.includes("(path hidden)") ? g.url : "",
    headers: Object.keys(g.headers ?? {}).map((name) => ({ name, value: "" })),
    sign: !!g.signing_secret,
    signing_secret: "",
    timeout_ms: String(g.timeout_ms ?? 300),
    on_error: g.on_error ?? "allow",
    cache_ttl_secs: String(g.cache_ttl_secs ?? 60),
  };
}

/** What is wrong with a form, by field; empty when it can be sent. */
export function problems(f: GuardrailForm): Partial<Record<keyof GuardrailForm, string>> {
  const out: Partial<Record<keyof GuardrailForm, string>> = {};
  if (!/^[A-Za-z0-9_-]{1,64}$/.test(f.name)) out.name = "Letters, digits, - and _, at most 64.";
  if (f.phases.length === 0) out.phases = "Choose when it looks.";
  if (f.kind === "builtin") {
    if (!f.pii && !f.secrets && !f.keywords && !f.tools) out.pii = "Choose at least one check.";
    if (f.pii && f.pii_entities.length === 0) out.pii_entities = "Choose what to look for.";
    if (f.keywords && f.keyword_words.length === 0) out.keyword_words = "Add a word or phrase.";
    if (f.tools && f.tools_allow.length === 0 && f.tools_deny.length === 0) out.tools_allow = "Allow or deny at least one tool.";
    if (f.tools && f.phases.includes("pre_call") === false && f.phases.includes("post_call") === false) out.phases = "Tools are checked before the call or on the answer.";
  } else {
    if (f.phases.includes("logging_only")) out.phases = "Only built-in checks can look at what is logged.";
    try {
      const u = new URL(f.url);
      if (u.protocol !== "https:" && u.protocol !== "http:") out.url = "An http or https address.";
    } catch {
      out.url = "The service's full address.";
    }
    if (f.headers.some((h) => !h.name.trim() || !h.value)) out.headers = "Each header needs a name and its value, typed again.";
    if (f.sign && f.signing_secret.length < 16) out.signing_secret = f.signing_secret ? "At least 16 characters." : "Type it again: it is never shown.";
    if (!/^\d+$/.test(f.timeout_ms) || Number(f.timeout_ms) < 1) out.timeout_ms = "Milliseconds, above 0.";
    if (!/^\d+$/.test(f.cache_ttl_secs)) out.cache_ttl_secs = "Seconds; 0 keeps no verdicts.";
  }
  return out;
}

/** The body the API takes for a form. */
export function bodyOf(f: GuardrailForm): Record<string, unknown> {
  const common = {
    name: f.name.trim(),
    kind: f.kind,
    enabled: f.enabled,
    phases: f.phases,
    default_on: f.default_on,
    models: f.models,
    stream_mode: f.stream_mode,
  };
  if (f.kind === "builtin") {
    return {
      ...common,
      builtin: {
        ...(f.pii ? { pii: { entities: f.pii_entities, action: f.pii_action } } : {}),
        ...(f.secrets ? { secrets: { action: f.secrets_action } } : {}),
        ...(f.keywords ? { keywords: { words: f.keyword_words, case_sensitive: f.keyword_case_sensitive, action: f.keyword_action } } : {}),
        ...(f.tools ? { tools: { allow: f.tools_allow, deny: f.tools_deny } } : {}),
      },
    };
  }
  return {
    ...common,
    url: f.url.trim(),
    headers: Object.fromEntries(f.headers.map((h) => [h.name.trim(), h.value])),
    ...(f.sign ? { signing_secret: f.signing_secret } : {}),
    timeout_ms: Number(f.timeout_ms),
    on_error: f.on_error,
    cache_ttl_secs: Number(f.cache_ttl_secs),
  };
}

export const RESULT_LABEL: Record<string, string> = {
  allowed: "Let through",
  blocked: "Blocked",
  masked: "Masked",
  failed: "Failed",
  skipped: "Skipped",
};

/** A test's answer in words. */
export function describeTest(r: TestResult): { tone: "ok" | "warn" | "bad"; text: string } {
  if (r.error) return { tone: "bad", text: `It failed: ${r.error}. ${r.on_error === "block" ? "Requests would be blocked." : "Requests would go on."}` };
  const v = r.verdict;
  if (!v || v.action === "allow") return { tone: "ok", text: "Let through." };
  if (v.action === "block") return { tone: "bad", text: v.reason ? `Blocked: ${v.reason}` : "Blocked." };
  const masked = v.texts.find((t) => t != null);
  return { tone: "warn", text: masked != null ? `Masked: ${masked}` : "Masked." };
}
