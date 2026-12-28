// The playground: requests to the model API with a key, and the answers as they arrive.

export type Role = "system" | "user" | "assistant" | "tool";

export interface ToolCall {
  id: string;
  name: string;
  /** The arguments as the model wrote them: JSON text, possibly unfinished while streaming. */
  arguments: string;
}

export interface Message {
  role: Role;
  content: string;
  tool_calls?: ToolCall[];
  /** For a tool's answer, which call it answers. */
  tool_call_id?: string;
}

export interface Settings {
  model: string;
  system: string;
  temperature: string;
  max_tokens: string;
  /** A JSON array of tools in OpenAI's format, or empty for none. */
  tools: string;
  stream: boolean;
}

export const EMPTY_SETTINGS: Settings = { model: "", system: "", temperature: "", max_tokens: "", tools: "", stream: true };

export interface Usage {
  prompt_tokens?: number;
  completion_tokens?: number;
  total_tokens?: number;
}

/** One answer, built up as it streams. */
export interface Answer {
  content: string;
  tool_calls: ToolCall[];
  finish_reason?: string;
  usage?: Usage;
  /** The deployment's model as the provider named it, when it says. */
  model?: string;
}

export const EMPTY_ANSWER: Answer = { content: "", tool_calls: [] };

/** The tools a settings form names, or why they cannot be read. */
export function parseTools(text: string): { tools?: unknown[]; error?: string } {
  if (!text.trim()) return {};
  let v: unknown;
  try {
    v = JSON.parse(text);
  } catch {
    return { error: "Tools must be JSON: an array of tools in OpenAI's format." };
  }
  if (!Array.isArray(v)) return { error: "Tools must be an array." };
  for (const [i, t] of v.entries()) {
    const fn = (t as { type?: unknown; function?: { name?: unknown } } | null)?.function;
    if ((t as { type?: unknown })?.type !== "function" || typeof fn?.name !== "string" || !fn.name) {
      return { error: `Tool ${i + 1} needs "type": "function" and a function with a name.` };
    }
  }
  return { tools: v };
}

/** What is wrong with the settings, by field. */
export function settingsProblems(s: Settings): Partial<Record<keyof Settings, string>> {
  const out: Partial<Record<keyof Settings, string>> = {};
  if (!s.model) out.model = "Choose a model.";
  if (s.temperature.trim()) {
    const t = Number(s.temperature);
    if (!Number.isFinite(t) || t < 0 || t > 2) out.temperature = "Between 0 and 2.";
  }
  if (s.max_tokens.trim()) {
    const n = Number(s.max_tokens);
    if (!Number.isInteger(n) || n < 1) out.max_tokens = "A whole number of tokens, 1 or more.";
  }
  const tools = parseTools(s.tools);
  if (tools.error) out.tools = tools.error;
  return out;
}

/** A chat completion request for a conversation so far. */
export function chatBody(s: Settings, messages: Message[]): Record<string, unknown> {
  const wire = messages.map((m) => {
    if (m.role === "tool") return { role: "tool", tool_call_id: m.tool_call_id, content: m.content };
    if (m.role === "assistant" && m.tool_calls?.length) {
      return {
        role: "assistant",
        content: m.content || null,
        tool_calls: m.tool_calls.map((c) => ({ id: c.id, type: "function", function: { name: c.name, arguments: c.arguments } })),
      };
    }
    return { role: m.role, content: m.content };
  });
  const body: Record<string, unknown> = {
    model: s.model,
    messages: s.system.trim() ? [{ role: "system", content: s.system }, ...wire] : wire,
  };
  if (s.temperature.trim()) body.temperature = Number(s.temperature);
  if (s.max_tokens.trim()) body.max_tokens = Number(s.max_tokens);
  const { tools } = parseTools(s.tools);
  if (tools) body.tools = tools;
  if (s.stream) {
    body.stream = true;
    body.stream_options = { include_usage: true };
  }
  return body;
}

/**
 * Splits server-sent events off the front of `buffer`: the `data` of each finished event, and
 * what is left over until more arrives.
 */
export function takeEvents(buffer: string): { events: string[]; rest: string } {
  const text = buffer.replace(/\r\n/g, "\n");
  const parts = text.split("\n\n");
  const rest = parts.pop() ?? "";
  const events = parts
    .map((block) =>
      block
        .split("\n")
        .filter((l) => l.startsWith("data:"))
        .map((l) => l.slice(5).replace(/^ /, ""))
        .join("\n"),
    )
    .filter((d) => d !== "");
  return { events, rest };
}

interface ChunkChoice {
  delta?: { content?: string | null; tool_calls?: { index: number; id?: string; function?: { name?: string; arguments?: string } }[] };
  finish_reason?: string | null;
}

/** An answer with one streamed chunk added. */
export function addChunk(a: Answer, chunk: { model?: string; choices?: ChunkChoice[]; usage?: Usage | null }): Answer {
  const next: Answer = { ...a, tool_calls: a.tool_calls.map((c) => ({ ...c })) };
  if (chunk.model) next.model = chunk.model;
  if (chunk.usage) next.usage = chunk.usage;
  const choice = chunk.choices?.[0];
  if (!choice) return next;
  if (choice.delta?.content) next.content += choice.delta.content;
  for (const t of choice.delta?.tool_calls ?? []) {
    const call = (next.tool_calls[t.index] ??= { id: "", name: "", arguments: "" });
    if (t.id) call.id = t.id;
    if (t.function?.name) call.name += t.function.name;
    if (t.function?.arguments) call.arguments += t.function.arguments;
  }
  if (choice.finish_reason) next.finish_reason = choice.finish_reason;
  return next;
}

/** A whole, non-streamed chat completion as an answer. */
export function answerOf(body: {
  model?: string;
  choices?: { message?: { content?: string | null; tool_calls?: { id: string; function: { name: string; arguments: string } }[] }; finish_reason?: string }[];
  usage?: Usage;
}): Answer {
  const choice = body.choices?.[0];
  return {
    content: choice?.message?.content ?? "",
    tool_calls: (choice?.message?.tool_calls ?? []).map((c) => ({ id: c.id, name: c.function.name, arguments: c.function.arguments })),
    finish_reason: choice?.finish_reason,
    usage: body.usage,
    model: body.model,
  };
}

/** A tool call's arguments laid out, or as written when they are not JSON. */
export function prettyArguments(text: string): string {
  try {
    return JSON.stringify(JSON.parse(text), null, 2);
  } catch {
    return text;
  }
}

/** What a failed call said, from the gateway's error body. */
export function errorText(status: number, body: string): string {
  try {
    const v = JSON.parse(body) as { error?: { message?: string }; detail?: string; title?: string };
    const message = v.error?.message ?? v.detail ?? v.title;
    if (message) return `${status}: ${message}`;
  } catch {
    // Not JSON: say what came back.
  }
  return body.trim() ? `${status}: ${body.trim().slice(0, 300)}` : `The gateway answered ${status}.`;
}

/** What a streamed or whole answer took. */
export interface Timing {
  /** Milliseconds until the first content arrived. */
  first_ms?: number;
  total_ms?: number;
  /** What the gateway says the call cost, in US dollars. */
  cost?: string;
}

/**
 * Sends a chat request through the dashboard's `/v1` route with a key, calling `onAnswer` as the
 * answer grows. Resolves with the final answer, or throws an Error saying what went wrong.
 */
export async function sendChat(
  key: string,
  body: Record<string, unknown>,
  onAnswer: (a: Answer, t: Timing) => void,
  signal?: AbortSignal,
): Promise<{ answer: Answer; timing: Timing }> {
  const started = performance.now();
  const resp = await fetch("/v1/chat/completions", {
    method: "POST",
    headers: { authorization: `Bearer ${key}`, "content-type": "application/json" },
    body: JSON.stringify(body),
    signal,
  });
  const timing: Timing = { cost: resp.headers.get("x-llmvega-response-cost") ?? undefined };
  if (!resp.ok) throw new Error(errorText(resp.status, await resp.text()));
  if (!body.stream || !resp.body) {
    const answer = answerOf(await resp.json());
    timing.total_ms = Math.round(performance.now() - started);
    timing.first_ms = timing.total_ms;
    onAnswer(answer, timing);
    return { answer, timing };
  }
  const reader = resp.body.pipeThrough(new TextDecoderStream()).getReader();
  let buffer = "";
  let answer = EMPTY_ANSWER;
  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    const { events, rest } = takeEvents(buffer + value);
    buffer = rest;
    for (const data of events) {
      if (data === "[DONE]") continue;
      const chunk = JSON.parse(data) as { error?: { message?: string } };
      if (chunk.error) throw new Error(chunk.error.message ?? "The stream ended with an error.");
      answer = addChunk(answer, chunk as Parameters<typeof addChunk>[1]);
      if (timing.first_ms === undefined && (answer.content || answer.tool_calls.length)) timing.first_ms = Math.round(performance.now() - started);
      onAnswer(answer, { ...timing });
    }
  }
  timing.total_ms = Math.round(performance.now() - started);
  onAnswer(answer, { ...timing });
  return { answer, timing };
}

export type Endpoint = "chat" | "embeddings" | "images" | "responses";

export const ENDPOINTS: { value: Endpoint; label: string; path: string }[] = [
  { value: "chat", label: "Chat", path: "/v1/chat/completions" },
  { value: "responses", label: "Responses", path: "/v1/responses" },
  { value: "embeddings", label: "Embeddings", path: "/v1/embeddings" },
  { value: "images", label: "Images", path: "/v1/images/generations" },
];

/** The request one of the other endpoints is sent, from a model and the text typed. */
export function otherBody(endpoint: Exclude<Endpoint, "chat">, model: string, text: string): Record<string, unknown> {
  if (endpoint === "embeddings") return { model, input: text };
  if (endpoint === "images") return { model, prompt: text, n: 1 };
  return { model, input: text };
}

/** What a responses call answered, as text. */
export function responsesText(body: { output_text?: string; output?: { type?: string; content?: { type?: string; text?: string }[] }[] }): string {
  if (body.output_text) return body.output_text;
  return (body.output ?? [])
    .filter((o) => o.type === "message")
    .flatMap((o) => o.content ?? [])
    .filter((c) => c.type === "output_text" && c.text)
    .map((c) => c.text)
    .join("");
}

/** An embedding's size and its first few values. */
export function embeddingSummary(body: { data?: { embedding?: number[] | string }[] }): { count: number; dimensions?: number; head: number[] } {
  const first = body.data?.[0]?.embedding;
  const vector = Array.isArray(first) ? first : [];
  return { count: body.data?.length ?? 0, dimensions: Array.isArray(first) ? first.length : undefined, head: vector.slice(0, 6) };
}

/** Where to see each generated image: its address, or its data as a data URL. */
export function imageSources(body: { data?: { url?: string; b64_json?: string }[] }): string[] {
  return (body.data ?? []).map((d) => d.url ?? (d.b64_json ? `data:image/png;base64,${d.b64_json}` : "")).filter((s) => s !== "");
}
