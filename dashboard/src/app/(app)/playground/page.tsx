"use client";

import { useQuery } from "@tanstack/react-query";
import { KeyRoundIcon, LoaderCircleIcon, PlusIcon, RotateCcwIcon, SendIcon, SquareIcon, WrenchIcon, XIcon } from "lucide-react";
import { useRef, useState } from "react";
import { toast } from "sonner";
import { EntityPicker, type Entity } from "@/components/entity-picker";
import { described, Field } from "@/components/forms/field";
import { PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { money } from "@/lib/format";
import type { Hub } from "@/lib/hub";
import {
  chatBody,
  EMPTY_ANSWER,
  EMPTY_SETTINGS,
  embeddingSummary,
  ENDPOINTS,
  errorText,
  imageSources,
  otherBody,
  prettyArguments,
  responsesText,
  sendChat,
  settingsProblems,
  type Answer,
  type Endpoint,
  type Message,
  type Settings,
  type Timing,
} from "@/lib/playground";

const MAX_PANELS = 3;

interface Panel {
  id: number;
  model: string;
  messages: Message[];
  answer?: Answer;
  timing?: Timing;
  error?: string;
  busy: boolean;
  /** For an endpoint other than chat: what came back. */
  result?: { text?: string; embedding?: ReturnType<typeof embeddingSummary>; images?: string[] };
  /** Answers typed for the tool calls of the last answer, by call id. */
  toolAnswers: Record<string, string>;
}

const newPanel = (id: number, model = ""): Panel => ({ id, model, messages: [], busy: false, toolAnswers: {} });

const MODE_FOR: Record<Endpoint, string> = { chat: "chat", responses: "chat", embeddings: "embedding", images: "chat" };

/** Tries models with a key: one conversation, or the same one with several models side by side. */
export default function PlaygroundPage() {
  const hub = useQuery({ queryKey: ["model-hub"], queryFn: async () => (await data(api.GET("/admin/v1/model_hub"))) as unknown as Hub });
  const [key, setKey] = useState("");
  const [endpoint, setEndpoint] = useState<Endpoint>("chat");
  const [settings, setSettings] = useState<Settings>(EMPTY_SETTINGS);
  const [panels, setPanels] = useState<Panel[]>([newPanel(1)]);
  const [prompt, setPrompt] = useState("");
  const [tried, setTried] = useState(false);
  const aborts = useRef(new Map<number, AbortController>());
  const nextId = useRef(2);

  const models = (hub.data?.data ?? []).filter((m) => !m.name.includes("*") && (endpoint === "images" || m.mode === MODE_FOR[endpoint])).map((m) => m.name);
  const update = (id: number, change: (p: Panel) => Panel) => setPanels((ps) => ps.map((p) => (p.id === id ? change(p) : p)));
  const settingsErrors = tried ? settingsProblems({ ...settings, model: "x" }) : {};
  const anyBusy = panels.some((p) => p.busy);

  async function runChat(panel: Panel, messages: Message[]) {
    const controller = new AbortController();
    aborts.current.set(panel.id, controller);
    update(panel.id, (p) => ({ ...p, messages, busy: true, error: undefined, answer: EMPTY_ANSWER, timing: undefined, toolAnswers: {} }));
    try {
      const { answer } = await sendChat(
        key,
        chatBody({ ...settings, model: panel.model }, messages),
        (answer, timing) => update(panel.id, (p) => ({ ...p, answer, timing })),
        controller.signal,
      );
      update(panel.id, (p) => ({
        ...p,
        busy: false,
        // A finished answer joins the conversation; one asking for tools waits for their answers.
        messages: [...messages, { role: "assistant", content: answer.content, tool_calls: answer.tool_calls.length ? answer.tool_calls : undefined }],
      }));
    } catch (e) {
      const aborted = e instanceof DOMException && e.name === "AbortError";
      update(panel.id, (p) => ({ ...p, busy: false, error: aborted ? "Stopped." : e instanceof Error ? e.message : String(e) }));
    } finally {
      aborts.current.delete(panel.id);
    }
  }

  async function runOther(panel: Panel, text: string) {
    update(panel.id, (p) => ({ ...p, busy: true, error: undefined, result: undefined, timing: undefined }));
    const started = performance.now();
    try {
      const path = ENDPOINTS.find((e) => e.value === endpoint)!.path;
      const resp = await fetch(path, {
        method: "POST",
        headers: { authorization: `Bearer ${key}`, "content-type": "application/json" },
        body: JSON.stringify(otherBody(endpoint as Exclude<Endpoint, "chat">, panel.model, text)),
      });
      const body = await resp.text();
      if (!resp.ok) throw new Error(errorText(resp.status, body));
      const v = JSON.parse(body);
      const result =
        endpoint === "embeddings" ? { embedding: embeddingSummary(v) } : endpoint === "images" ? { images: imageSources(v) } : { text: responsesText(v) };
      const total = Math.round(performance.now() - started);
      update(panel.id, (p) => ({ ...p, busy: false, result, timing: { total_ms: total, cost: resp.headers.get("x-llmvega-response-cost") ?? undefined } }));
    } catch (e) {
      update(panel.id, (p) => ({ ...p, busy: false, error: e instanceof Error ? e.message : String(e) }));
    }
  }

  function send() {
    setTried(true);
    if (!key.trim()) return toast.error("Give a key to call models with.");
    if (Object.keys(settingsProblems({ ...settings, model: "x" })).length > 0) return;
    if (panels.some((p) => !p.model)) return toast.error("Choose a model for each column.");
    const text = prompt.trim();
    if (!text) return toast.error("Type something to send.");
    setPrompt("");
    for (const p of panels) {
      if (endpoint === "chat") void runChat(p, [...p.messages, { role: "user", content: text }]);
      else void runOther(p, text);
    }
  }

  function answerTools(panel: Panel) {
    const calls = panel.messages.at(-1)?.tool_calls ?? [];
    const answers: Message[] = calls.map((c) => ({ role: "tool", tool_call_id: c.id, content: panel.toolAnswers[c.id] ?? "" }));
    void runChat(panel, [...panel.messages, ...answers]);
  }

  const reset = () => setPanels((ps) => ps.map((p) => ({ ...newPanel(p.id, p.model) })));

  return (
    <div className="space-y-6">
      <PageHeader
        title="Playground"
        description="Call models as a client would, with a key: streaming, tool calls, and several models side by side. Requests count against the key's budgets and limits, and are recorded like any other."
        actions={
          <Button variant="outline" onClick={reset} disabled={anyBusy}>
            <RotateCcwIcon /> Start again
          </Button>
        }
      />
      <KeyCard value={key} onChange={setKey} />

      <Card>
        <CardHeader>
          <CardTitle>Settings</CardTitle>
          <CardDescription>The same for every column.</CardDescription>
        </CardHeader>
        <CardContent className="grid gap-4">
          <div className="flex flex-wrap items-end gap-4">
            <div className="grid gap-1.5">
              <Label htmlFor="pg-endpoint">Call</Label>
              <Select
                value={endpoint}
                onValueChange={(v) => {
                  setEndpoint(v as Endpoint);
                  reset();
                }}
              >
                <SelectTrigger id="pg-endpoint" className="w-48">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {ENDPOINTS.map((e) => (
                    <SelectItem key={e.value} value={e.value}>
                      {e.label} <span className="text-xs text-muted-foreground">{e.path}</span>
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
            {endpoint === "chat" && (
              <>
                <Field id="pg-temperature" label="Temperature" error={settingsErrors.temperature}>
                  <Input {...described("pg-temperature", settingsErrors.temperature)} className="w-28" inputMode="decimal" placeholder="Default" value={settings.temperature} onChange={(e) => setSettings((s) => ({ ...s, temperature: e.target.value }))} />
                </Field>
                <Field id="pg-max" label="Most tokens out" error={settingsErrors.max_tokens}>
                  <Input {...described("pg-max", settingsErrors.max_tokens)} className="w-32" inputMode="numeric" placeholder="Default" value={settings.max_tokens} onChange={(e) => setSettings((s) => ({ ...s, max_tokens: e.target.value }))} />
                </Field>
                <div className="flex items-center gap-2 pb-2">
                  <Checkbox id="pg-stream" checked={settings.stream} onCheckedChange={(v) => setSettings((s) => ({ ...s, stream: v === true }))} />
                  <Label htmlFor="pg-stream" className="font-normal">
                    Stream the answer
                  </Label>
                </div>
              </>
            )}
          </div>
          {endpoint === "chat" && (
            <div className="grid gap-4 lg:grid-cols-2">
              <Field id="pg-system" label="System prompt">
                <Textarea {...described("pg-system")} className="min-h-24" value={settings.system} onChange={(e) => setSettings((s) => ({ ...s, system: e.target.value }))} />
              </Field>
              <Field id="pg-tools" label="Tools" hint="Optional. A JSON array of tools in OpenAI's format." error={settingsErrors.tools}>
                <Textarea
                  {...described("pg-tools", settingsErrors.tools, true)}
                  className="min-h-24 font-mono text-xs"
                  spellCheck={false}
                  placeholder='[{"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}}}]'
                  value={settings.tools}
                  onChange={(e) => setSettings((s) => ({ ...s, tools: e.target.value }))}
                />
              </Field>
            </div>
          )}
        </CardContent>
      </Card>

      <div className={`grid gap-4 ${panels.length === 1 ? "" : panels.length === 2 ? "lg:grid-cols-2" : "lg:grid-cols-3"}`}>
        {panels.map((p, i) => (
          <section key={p.id} aria-label={`Column ${i + 1}`} data-testid={`column-${i + 1}`} className="flex min-w-0 flex-col gap-3 rounded-lg border p-4">
            <div className="flex items-end gap-2">
              <div className="grid flex-1 gap-1.5">
                <Label htmlFor={`pg-model-${p.id}`}>Model</Label>
                <Select value={p.model} onValueChange={(m) => update(p.id, (x) => ({ ...x, model: m }))}>
                  <SelectTrigger id={`pg-model-${p.id}`}>
                    <SelectValue placeholder="Choose a model" />
                  </SelectTrigger>
                  <SelectContent>
                    {models.map((m) => (
                      <SelectItem key={m} value={m}>
                        {m}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
              {p.busy && (
                <Button variant="outline" size="icon" aria-label="Stop" onClick={() => aborts.current.get(p.id)?.abort()}>
                  <SquareIcon />
                </Button>
              )}
              {panels.length > 1 && (
                <Button variant="ghost" size="icon" aria-label={`Remove column ${i + 1}`} disabled={p.busy} onClick={() => setPanels((ps) => ps.filter((x) => x.id !== p.id))}>
                  <XIcon />
                </Button>
              )}
            </div>
            <Conversation panel={p} endpoint={endpoint} onToolAnswer={(id, text) => update(p.id, (x) => ({ ...x, toolAnswers: { ...x.toolAnswers, [id]: text } }))} onSendTools={() => answerTools(p)} />
          </section>
        ))}
      </div>
      {panels.length < MAX_PANELS && (
        <Button
          variant="outline"
          disabled={anyBusy}
          onClick={() => {
            const id = nextId.current++;
            setPanels((ps) => [...ps, newPanel(id)]);
          }}
        >
          <PlusIcon /> Compare with another model
        </Button>
      )}

      <form
        className="sticky bottom-0 grid gap-2 border-t bg-background py-4"
        onSubmit={(e) => {
          e.preventDefault();
          send();
        }}
      >
        <Label htmlFor="pg-prompt">{endpoint === "images" ? "Describe the image" : endpoint === "embeddings" ? "Text to embed" : "Message"}</Label>
        <div className="flex gap-2">
          <Textarea
            id="pg-prompt"
            className="min-h-16"
            value={prompt}
            onChange={(e) => setPrompt(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
                e.preventDefault();
                send();
              }
            }}
          />
          <Button type="submit" className="self-end" disabled={anyBusy}>
            {anyBusy ? <LoaderCircleIcon className="animate-spin" /> : <SendIcon />} Send
          </Button>
        </div>
        <p className="text-xs text-muted-foreground">Ctrl or ⌘ and Enter sends.{panels.length > 1 && " Every column is sent the same, at once."}</p>
      </form>
    </div>
  );
}

function Stats({ timing, answer }: { timing?: Timing; answer?: Answer }) {
  if (!timing) return null;
  const parts = [
    timing.first_ms !== undefined && timing.first_ms !== timing.total_ms && `first words ${timing.first_ms} ms`,
    timing.total_ms !== undefined && `${timing.total_ms} ms`,
    answer?.usage?.total_tokens !== undefined && `${answer.usage.prompt_tokens ?? 0} in, ${answer.usage.completion_tokens ?? 0} out`,
    timing.cost !== undefined && money(timing.cost),
  ].filter(Boolean);
  return (
    <p className="text-xs text-muted-foreground" data-testid="stats">
      {parts.join(" · ")}
    </p>
  );
}

function Conversation({ panel, endpoint, onToolAnswer, onSendTools }: { panel: Panel; endpoint: Endpoint; onToolAnswer: (id: string, text: string) => void; onSendTools: () => void }) {
  const last = panel.messages.at(-1);
  const pendingTools = !panel.busy && last?.role === "assistant" && (last.tool_calls?.length ?? 0) > 0 ? last.tool_calls! : [];
  // While an answer streams, it is shown after the conversation so far.
  const shown: Message[] = panel.busy && panel.answer ? [...panel.messages, { role: "assistant", content: panel.answer.content, tool_calls: panel.answer.tool_calls }] : panel.messages;

  if (endpoint !== "chat") {
    return (
      <div className="grid gap-2" aria-live="polite">
        {panel.busy && <LoaderCircleIcon className="animate-spin text-muted-foreground" aria-label="Waiting" />}
        {panel.error && (
          <p role="alert" className="text-sm text-destructive">
            {panel.error}
          </p>
        )}
        {panel.result?.text !== undefined && <p className="whitespace-pre-wrap text-sm" data-testid="answer">{panel.result.text}</p>}
        {panel.result?.embedding && (
          <div className="text-sm" data-testid="answer">
            <p>
              {panel.result.embedding.count} {panel.result.embedding.count === 1 ? "vector" : "vectors"} of {panel.result.embedding.dimensions ?? "?"} numbers
            </p>
            <p className="font-mono text-xs text-muted-foreground">[{panel.result.embedding.head.map((n) => n.toFixed(4)).join(", ")}, …]</p>
          </div>
        )}
        {panel.result?.images && (
          <div className="grid gap-2" data-testid="answer">
            {panel.result.images.length === 0 && <p className="text-sm text-muted-foreground">No image came back.</p>}
            {panel.result.images.map((src) => (
              // eslint-disable-next-line @next/next/no-img-element -- a provider's address or a data URL, not a page asset
              <img key={src.slice(0, 64)} src={src} alt="What the model made" className="max-h-80 rounded-md border object-contain" />
            ))}
          </div>
        )}
        <Stats timing={panel.timing} />
      </div>
    );
  }

  return (
    <div className="grid gap-3" aria-live="polite">
      {shown.length === 0 && !panel.error && <p className="text-sm text-muted-foreground">Nothing sent yet.</p>}
      {shown.map((m, i) => (
        <div key={i} className={`grid gap-1 rounded-md px-3 py-2 text-sm ${m.role === "user" ? "bg-muted" : m.role === "tool" ? "border border-dashed" : ""}`} data-testid={m.role === "assistant" ? "answer" : undefined}>
          <span className="text-xs font-medium text-muted-foreground">{m.role === "user" ? "You" : m.role === "tool" ? "Tool's answer" : "Model"}</span>
          {m.content && <p className="whitespace-pre-wrap">{m.content}</p>}
          {m.tool_calls?.map((c) => (
            <div key={c.id || c.name} className="grid gap-1 rounded-md bg-muted/60 p-2" data-testid="tool-call">
              <span className="flex items-center gap-1 text-xs font-medium">
                <WrenchIcon className="size-3" aria-hidden /> Calls <code>{c.name}</code>
              </span>
              <pre className="overflow-x-auto font-mono text-xs">{prettyArguments(c.arguments)}</pre>
            </div>
          ))}
        </div>
      ))}
      {panel.busy && !panel.answer?.content && !panel.answer?.tool_calls.length && <LoaderCircleIcon className="animate-spin text-muted-foreground" aria-label="Waiting" />}
      {panel.error && (
        <p role="alert" className="text-sm text-destructive">
          {panel.error}
        </p>
      )}
      {pendingTools.length > 0 && (
        <form
          className="grid gap-2 rounded-md border p-3"
          onSubmit={(e) => {
            e.preventDefault();
            onSendTools();
          }}
        >
          <p className="text-sm font-medium">The model asks for {pendingTools.length === 1 ? "a tool" : "tools"}. Answer as the tool would:</p>
          {pendingTools.map((c) => (
            <Field key={c.id} id={`tool-${panel.id}-${c.id}`} label={`What ${c.name} returns`}>
              <Textarea
                id={`tool-${panel.id}-${c.id}`}
                className="font-mono text-xs"
                placeholder='{"temperature": 12}'
                value={panel.toolAnswers[c.id] ?? ""}
                onChange={(e) => onToolAnswer(c.id, e.target.value)}
              />
            </Field>
          ))}
          <Button type="submit" size="sm" className="justify-self-end">
            Send {pendingTools.length === 1 ? "the answer" : "the answers"}
          </Button>
        </form>
      )}
      {panel.answer?.finish_reason && !panel.busy && panel.answer.finish_reason !== "stop" && panel.answer.finish_reason !== "tool_calls" && (
        <Badge variant="outline" className="justify-self-start">
          Stopped: {panel.answer.finish_reason}
        </Badge>
      )}
      <Stats timing={panel.timing} answer={panel.answer} />
    </div>
  );
}

/** The key requests are made with: pasted, or made here for an hour. It is kept only on this page. */
function KeyCard({ value, onChange }: { value: string; onChange: (k: string) => void }) {
  const { can, canAt } = useSession();
  const instance = canAt("keys:write", { type: "instance" });
  const [team, setTeam] = useState<Entity | null>(null);
  const [busy, setBusy] = useState(false);
  const [made, setMade] = useState<string>();

  async function make() {
    if (!instance && !team) return toast.error("Choose the team the key is for.");
    setBusy(true);
    try {
      const created = (await data(
        api.POST("/admin/v1/keys", {
          body: { name: `Playground ${new Date().toISOString().slice(0, 16).replace("T", " ")}`, expires_in: "1h", metadata: { playground: true }, ...(team ? { team_id: team.entity_id } : {}) } as never,
        }),
      )) as unknown as { key: string; expires_at?: string };
      onChange(created.key);
      setMade(created.expires_at ?? undefined);
      toast.success("A key for the next hour is in use");
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not make a key");
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle>Key</CardTitle>
        <CardDescription>Requests are made with this key, so its models, budgets and limits apply. It stays on this page and is gone when you leave it.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4 md:grid-cols-2">
        <Field id="pg-key" label="A key" hint={made ? `Made here; it stops working at ${new Date(made).toLocaleTimeString()}.` : "Paste one of yours."}>
          <Input
            {...described("pg-key", undefined, true)}
            type="password"
            autoComplete="off"
            placeholder="sk-…"
            value={value}
            onChange={(e) => {
              setMade(undefined);
              onChange(e.target.value);
            }}
          />
        </Field>
        {can("keys:write") && (
          <div className="grid content-end gap-2">
            {!instance && <EntityPicker value={team} onChange={setTeam} types={["team"]} hideType idPrefix="pg-team" />}
            <Button variant="outline" className="justify-self-start" onClick={() => void make()} disabled={busy}>
              {busy ? <LoaderCircleIcon className="animate-spin" /> : <KeyRoundIcon />} Make a key for an hour
            </Button>
          </div>
        )}
      </CardContent>
    </Card>
  );
}
