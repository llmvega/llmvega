// The model hub: the models callers can name, with what they can do and cost.

export interface HubModel {
  name: string;
  /** What it is for, when its group says. */
  description?: string | null;
  mode: "chat" | "embedding" | "rerank" | string;
  providers: string[];
  deployments: number;
  max_input_tokens?: number | null;
  max_output_tokens?: number | null;
  /** US dollars per million tokens, as decimal text. */
  input_per_million?: string | null;
  output_per_million?: string | null;
  supports: string[];
  tags: string[];
}

export interface Hub {
  data: HubModel[];
  public: boolean;
}

const CAPABILITIES: Record<string, string> = {
  vision: "Images in",
  pdf_input: "PDFs in",
  audio_input: "Audio in",
  audio_output: "Audio out",
  function_calling: "Tools",
  parallel_function_calling: "Parallel tools",
  tool_choice: "Tool choice",
  response_schema: "Structured output",
  reasoning: "Reasoning",
  prompt_caching: "Prompt caching",
  system_messages: "System prompt",
  web_search: "Web search",
  computer_use: "Computer use",
  assistant_prefill: "Prefill",
  video_input: "Video in",
  native_streaming: "Streaming",
};

/** A capability as people say it: `function_calling` reads "Tools". Unknown ones are spelled out. */
export function capabilityLabel(name: string): string {
  if (CAPABILITIES[name]) return CAPABILITIES[name];
  const words = name.replace(/^supports_/, "").replace(/_/g, " ");
  return words.charAt(0).toUpperCase() + words.slice(1);
}

/** Capabilities in a steady order: the well-known ones first, as listed above, then the rest by name. */
export function orderedCapabilities(names: string[]): string[] {
  const known = Object.keys(CAPABILITIES);
  const rank = (n: string) => (known.includes(n) ? known.indexOf(n) : known.length);
  return [...new Set(names)].sort((a, b) => rank(a) - rank(b) || a.localeCompare(b));
}

/**
 * A price per million tokens: `$0.165`, `$15`, `$0.0375`. Small prices keep enough digits to tell
 * them apart, and none is rounded to zero. Unpriced reads as a dash.
 */
export function formatPerMillion(price?: string | null): string {
  if (price === undefined || price === null || price === "") return "—";
  const n = Number(price);
  if (!Number.isFinite(n)) return "—";
  if (n === 0) return "Free";
  const digits = n >= 1 ? 2 : Math.min(10, 2 - Math.floor(Math.log10(n)));
  const fixed = n.toFixed(digits).replace(/(\.\d*?)0+$/, "$1").replace(/\.$/, "");
  return `$${fixed}`;
}

/** A token count as a size: 128000 reads "128K", 1048576 "1M", 1500000 "1.5M". */
export function formatTokens(n?: number | null): string {
  if (n === undefined || n === null) return "—";
  if (n >= 1_000_000) return `${trim(n / 1_000_000)}M`;
  if (n >= 1_000) return `${trim(n / 1_000)}K`;
  return String(n);
}

function trim(x: number) {
  const s = x >= 100 ? Math.round(x).toString() : x.toFixed(1);
  return s.replace(/\.0$/, "");
}

export interface HubFilter {
  text?: string;
  mode?: string;
  capability?: string;
}

/** Models matching a search by name, provider or tag, a mode and a capability. */
export function filterHub(models: HubModel[], f: HubFilter): HubModel[] {
  const text = f.text?.trim().toLowerCase();
  const matches = (m: HubModel) =>
    !text || m.name.toLowerCase().includes(text) || !!m.description?.toLowerCase().includes(text) || m.providers.some((p) => p.toLowerCase().includes(text)) || m.tags.some((t) => t.toLowerCase().includes(text));
  return models.filter((m) => matches(m) && (!f.mode || m.mode === f.mode) && (!f.capability || m.supports.includes(f.capability)));
}

export type HubSort = "name" | "input" | "context";

/** By name; or cheapest first, unpriced last; or longest context first, unknown last. */
export function sortHub(models: HubModel[], by: HubSort): HubModel[] {
  const last = (v: number | undefined) => (v === undefined || Number.isNaN(v) ? Number.POSITIVE_INFINITY : v);
  const key = (m: HubModel) => {
    if (by === "input") return last(m.input_per_million == null ? undefined : Number(m.input_per_million));
    if (by === "context") return last(m.max_input_tokens == null ? undefined : -m.max_input_tokens);
    return 0;
  };
  return [...models].sort((a, b) => key(a) - key(b) || a.name.localeCompare(b.name));
}

/** Every capability any of these models has, for a filter. */
export function capabilitiesOf(models: HubModel[]): string[] {
  return orderedCapabilities(models.flatMap((m) => m.supports));
}
