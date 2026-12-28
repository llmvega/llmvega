// The request debugger: what each deployment of a model would be sent for a chat request.

export interface DeploymentRequest {
  deployment: string;
  provider: string;
  model: string;
  method?: string | null;
  url?: string | null;
  headers: [string, string][];
  body?: unknown;
  dropped: string[];
  emulated: string[];
  error?: string | null;
}

export interface Preview {
  model: string;
  deployments: DeploymentRequest[];
}

/** A request to start from, for a model. */
export function sampleRequest(model: string): string {
  return JSON.stringify(
    {
      model,
      messages: [
        { role: "system", content: "You answer in one sentence." },
        { role: "user", content: "What is the capital of Norway?" },
      ],
      temperature: 0.2,
      max_tokens: 200,
    },
    null,
    2,
  );
}

/** The request typed, or why it cannot be sent. */
export function readRequest(text: string): { request?: Record<string, unknown>; error?: string } {
  let v: unknown;
  try {
    v = JSON.parse(text);
  } catch (e) {
    return { error: `Not JSON: ${e instanceof Error ? e.message : String(e)}` };
  }
  if (typeof v !== "object" || v === null || Array.isArray(v)) return { error: "A chat completion request is a JSON object." };
  const r = v as Record<string, unknown>;
  if (typeof r.model !== "string" || !r.model) return { error: "Name the model, as `model`." };
  if (!Array.isArray(r.messages)) return { error: "Give the conversation, as `messages`." };
  return { request: r };
}

/** The request with `model` set to another one, keeping the rest as typed when it can be read. */
export function withModel(text: string, model: string): string {
  const { request } = readRequest(text);
  if (!request) return sampleRequest(model);
  return JSON.stringify({ ...request, model }, null, 2);
}

/** What a transform-report entry means. */
export function describeChange(entry: string, kind: "dropped" | "emulated"): string {
  const known: Record<string, string> = {
    system_message_moved_to_top: "System messages are sent as the provider's own system prompt.",
    json_schema_via_forced_tool: "Structured output is asked for as a forced tool call.",
    reasoning_effort_as_thinking_budget: "The reasoning effort is sent as a thinking budget.",
    max_tokens_raised_above_thinking_budget: "The output limit is raised above the thinking budget, as the provider requires.",
    "response_format.json_object": "JSON mode is not supported by this provider, so it is left out.",
    "message.name": "Names on messages are left out.",
  };
  if (known[entry]) return known[entry];
  return kind === "dropped" ? `\`${entry}\` is not supported by this provider, so it is left out.` : `\`${entry}\` is provided another way.`;
}

/** The request as a curl command, to try by hand once the hidden values are filled in. */
export function curlOf(d: DeploymentRequest): string | undefined {
  if (!d.url) return undefined;
  const quote = (s: string) => `'${s.replace(/'/g, `'\\''`)}'`;
  const lines = [`curl -X ${d.method ?? "POST"} ${quote(d.url)}`];
  for (const [k, v] of d.headers) lines.push(`  -H ${quote(`${k}: ${v}`)}`);
  if (d.body !== undefined && d.body !== null) lines.push(`  -d ${quote(JSON.stringify(d.body))}`);
  return lines.join(" \\\n");
}
