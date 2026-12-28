// MCP servers, search tools, prompts and vector stores: what is checked before anything is sent,
// and the bodies the management API takes.

/** An organization's id, or `shared` for something every organization may be granted. */
export const SHARED = "shared";

const NAME = /^[A-Za-z0-9_-]{1,64}$/;
/** Headers the gateway sets itself, which a server's headers may not. */
const RESERVED_HEADERS = ["host", "content-length", "content-type", "transfer-encoding", "connection", "accept"];
const HEADER_NAME = /^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/;

export const SEARCH_PROVIDERS = ["tavily", "exa", "brave", "perplexity", "google_pse", "serper", "searxng"] as const;
export type SearchProvider = (typeof SEARCH_PROVIDERS)[number];
export const SEARCH_PROVIDER_LABEL: Record<SearchProvider, string> = {
  tavily: "Tavily",
  exa: "Exa",
  brave: "Brave",
  perplexity: "Perplexity",
  google_pse: "Google programmable search",
  serper: "Serper",
  searxng: "SearXNG",
};

export const PROMPT_ROLES = ["system", "developer", "user", "assistant"] as const;

type Problems<T> = Partial<Record<keyof T, string>>;

function isHttpUrl(s: string): boolean {
  try {
    const u = new URL(s);
    return u.protocol === "http:" || u.protocol === "https:";
  } catch {
    return false;
  }
}

function timeoutProblem(ms: string): string | undefined {
  const n = Number(ms);
  return Number.isInteger(n) && n >= 1 && n <= 600000 ? undefined : "A whole number of milliseconds, from 1 to 600000.";
}

// ---------------------------------------------------------------------------------------------
// MCP servers
// ---------------------------------------------------------------------------------------------

export interface Header {
  name: string;
  value: string;
}

export interface ServerForm {
  name: string;
  description: string;
  url: string;
  owner: string;
  /** Replaces the stored headers when `changeHeaders` is set, or on a new server. */
  headers: Header[];
  changeHeaders: boolean;
  allowedTools: string[];
  availableToAll: boolean;
  enabled: boolean;
  timeoutMs: string;
  /** Dollars a call of any of its tools costs; empty for nothing. */
  costPerCall: string;
  /** Prices for particular tools, in place of `costPerCall`. */
  toolCosts: ToolCost[];
}

export interface ToolCost {
  tool: string;
  cost: string;
}

const isDollars = (s: string) => /^\d+(\.\d+)?$/.test(s);

export function serverProblems(f: ServerForm): Problems<ServerForm> {
  const out: Problems<ServerForm> = {};
  const name = f.name.trim();
  if (!NAME.test(name) || name.includes("__")) out.name = "Letters, digits, - and _ (not __), at most 64.";
  if (!isHttpUrl(f.url.trim())) out.url = "An http:// or https:// address.";
  if (f.changeHeaders) {
    const names = f.headers.map((h) => h.name.trim().toLowerCase());
    const bad = f.headers.find((h) => !HEADER_NAME.test(h.name.trim()) || !h.value.trim() || /[\r\n]/.test(h.value));
    const reserved = names.find((n) => RESERVED_HEADERS.includes(n));
    if (bad) out.headers = "Each header needs a name and a value on one line.";
    else if (reserved) out.headers = `${reserved} is set by the gateway.`;
    else if (new Set(names).size !== names.length) out.headers = "Each header once.";
  }
  if (new Set(f.allowedTools).size !== f.allowedTools.length) out.allowedTools = "Each tool once.";
  const timeout = timeoutProblem(f.timeoutMs);
  if (timeout) out.timeoutMs = timeout;
  if (!f.owner) out.owner = "Choose the organization it belongs to.";
  const cost = f.costPerCall.trim();
  if (cost && !isDollars(cost)) out.costPerCall = "Dollars, such as 0.002.";
  const tools = f.toolCosts.map((t) => t.tool.trim());
  if (f.toolCosts.some((t) => !t.tool.trim() || !isDollars(t.cost.trim()))) out.toolCosts = "Give each tool its name and a price in dollars.";
  else if (new Set(tools).size !== tools.length) out.toolCosts = "Each tool once.";
  else if (tools.length > 500) out.toolCosts = "At most 500 tools.";
  return out;
}

/** The body for adding a server, or replacing one (which keeps its headers unless they change). */
export function serverBody(f: ServerForm) {
  const description = f.description.trim();
  return {
    name: f.name.trim(),
    url: f.url.trim(),
    ...(description ? { description } : {}),
    ...(f.owner !== SHARED ? { organization_id: f.owner } : {}),
    ...(f.changeHeaders ? { headers: Object.fromEntries(f.headers.map((h) => [h.name.trim(), h.value])) } : {}),
    allowed_tools: f.allowedTools,
    available_to_all: f.availableToAll,
    enabled: f.enabled,
    timeout_ms: Number(f.timeoutMs),
    cost_per_call: f.costPerCall.trim() || null,
    tool_costs: Object.fromEntries(f.toolCosts.map((t) => [t.tool.trim(), t.cost.trim()])),
  };
}

// ---------------------------------------------------------------------------------------------
// Search tools
// ---------------------------------------------------------------------------------------------

export interface SearchToolForm {
  name: string;
  description: string;
  provider: SearchProvider;
  /** A new key; left empty, a stored one is kept. */
  apiKey: string;
  hasKey: boolean;
  removeKey: boolean;
  apiBase: string;
  engineId: string;
  costPerQuery: string;
  owner: string;
  availableToAll: boolean;
  enabled: boolean;
  timeoutMs: string;
}

export function searchToolProblems(f: SearchToolForm): Problems<SearchToolForm> {
  const out: Problems<SearchToolForm> = {};
  if (!NAME.test(f.name.trim())) out.name = "Letters, digits, - and _, at most 64.";
  const keyed = f.provider !== "searxng";
  const willHaveKey = f.apiKey.trim() !== "" || (f.hasKey && !f.removeKey);
  if (keyed && !willHaveKey) out.apiKey = `${SEARCH_PROVIDER_LABEL[f.provider]} needs its key.`;
  if (/[\r\n]/.test(f.apiKey)) out.apiKey = "A key is on one line.";
  const base = f.apiBase.trim();
  if (f.provider === "searxng" && !base) out.apiBase = "SearXNG needs its address.";
  else if (base && !isHttpUrl(base)) out.apiBase = "An http:// or https:// address.";
  if (f.provider === "google_pse" && !f.engineId.trim()) out.engineId = "Google needs the search engine's id (cx).";
  const cost = f.costPerQuery.trim();
  if (cost && !(/^\d+(\.\d+)?$/.test(cost) && Number(cost) >= 0)) out.costPerQuery = "Dollars, such as 0.005.";
  const timeout = timeoutProblem(f.timeoutMs);
  if (timeout) out.timeoutMs = timeout;
  if (!f.owner) out.owner = "Choose the organization it belongs to.";
  return out;
}

export function searchToolBody(f: SearchToolForm) {
  const pick = (s: string) => (s.trim() ? s.trim() : undefined);
  const apiKey = f.apiKey.trim() ? f.apiKey.trim() : f.removeKey ? "" : undefined;
  return {
    name: f.name.trim(),
    provider: f.provider,
    description: pick(f.description),
    ...(apiKey !== undefined ? { api_key: apiKey } : {}),
    api_base: pick(f.apiBase),
    engine_id: f.provider === "google_pse" ? pick(f.engineId) : undefined,
    cost_per_query: pick(f.costPerQuery),
    ...(f.owner !== SHARED ? { organization_id: f.owner } : {}),
    available_to_all: f.availableToAll,
    enabled: f.enabled,
    timeout_ms: Number(f.timeoutMs),
  };
}

// ---------------------------------------------------------------------------------------------
// Prompts
// ---------------------------------------------------------------------------------------------

export interface PromptMessage {
  role: string;
  content: string;
}

/** The variables a template uses, each once, in the order they first appear; or what is wrong. */
export function variablesOf(messages: PromptMessage[]): { variables: string[]; error?: string } {
  const out: string[] = [];
  for (const m of messages) {
    let rest = m.content;
    for (let start = rest.indexOf("{{"); start >= 0; start = rest.indexOf("{{")) {
      const after = rest.slice(start + 2);
      const end = after.indexOf("}}");
      if (end < 0) return { variables: out, error: "A {{ is never closed with }}." };
      const name = after.slice(0, end).trim();
      if (!/^[A-Za-z_][A-Za-z0-9_.-]{0,63}$/.test(name)) {
        return { variables: out, error: `{{${after.slice(0, end)}}} is not a variable: use {{name}}, with letters, digits, _, - and .` };
      }
      if (!out.includes(name)) out.push(name);
      rest = after.slice(end + 2);
    }
  }
  return { variables: out };
}

export interface PromptForm {
  name: string;
  description: string;
  owner: string;
  messages: PromptMessage[];
  model: string;
  /** JSON: defaults for the request, such as temperature. */
  parameters: string;
  note: string;
  live: boolean;
}

export function promptProblems(f: PromptForm, isNew: boolean): Problems<PromptForm> {
  const out: Problems<PromptForm> = {};
  if (isNew && !NAME.test(f.name.trim())) out.name = "Letters, digits, - and _, at most 64.";
  if (f.messages.length === 0) out.messages = "Add a message.";
  else if (f.messages.some((m) => !m.content.trim())) out.messages = "Each message needs some text.";
  else {
    const { error } = variablesOf(f.messages);
    if (error) out.messages = error;
  }
  const params = jsonObject(f.parameters);
  if ("error" in params) out.parameters = params.error;
  if (isNew && !f.owner) out.owner = "Choose who it belongs to.";
  return out;
}

/** The fields a new version takes. */
export function versionBody(f: PromptForm) {
  const params = jsonObject(f.parameters);
  return {
    messages: f.messages.map((m) => ({ role: m.role, content: m.content })),
    model: f.model.trim() || undefined,
    parameters: "value" in params ? params.value : {},
    note: f.note.trim() || undefined,
    live: f.live,
  };
}

// ---------------------------------------------------------------------------------------------
// Shared
// ---------------------------------------------------------------------------------------------

/** A JSON object typed into a box; empty is `{}`. */
export function jsonObject(text: string): { value: Record<string, unknown> } | { error: string } {
  if (!text.trim()) return { value: {} };
  try {
    const v: unknown = JSON.parse(text);
    if (v === null || typeof v !== "object" || Array.isArray(v)) return { error: "A JSON object, such as {\"a\": 1}." };
    return { value: v as Record<string, unknown> };
  } catch {
    return { error: "This is not valid JSON." };
  }
}

/** A size in bytes, as people read it. */
export function bytes(n: number): string {
  if (n < 1024) return `${n} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v < 10 ? v.toFixed(1) : Math.round(v)} ${units[i]}`;
}
