"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { useQuery } from "@tanstack/react-query";
import { CircleCheckIcon, CircleXIcon, LoaderCircleIcon, PlugZapIcon, PlusIcon, Trash2Icon } from "lucide-react";
import { useState } from "react";
import { Controller, useFieldArray, useForm } from "react-hook-form";
import { z } from "zod";
import { described, Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { api, data, type Schemas } from "@/lib/api/client";

export type StoredModel = Schemas["StoredModelView"];
type Body = Schemas["StoredModelBody"];

/**
 * Credential names a model or a saved credential may hold: values only, never names of files,
 * profiles or roles (`SECRET_CREDENTIALS` and `PLAIN_CREDENTIALS` in admin/stored_models.rs).
 */
export const CREDENTIAL_NAMES = [
  "aws_access_key_id",
  "aws_secret_access_key",
  "aws_session_token",
  "access_token",
  "azure_client_secret",
  "vertex_credentials",
  "vertex_project",
  "account_id",
  "azure_tenant_id",
  "azure_client_id",
] as const;

const count = z
  .string()
  .trim()
  .refine((v) => v === "" || /^\d+$/.test(v), { message: "A whole number, or empty." });

const pair = z.object({ name: z.string(), value: z.string() });

/** A price per token as the API takes it: a plain decimal string, or empty for none. */
const price = z
  .string()
  .trim()
  .refine((v) => v === "" || /^\d+(\.\d+)?$/.test(v), { message: "A decimal number, such as 0.0000025." });

const schema = z
  .object({
    model_group: z
      .string()
      .trim()
      .min(1, "Name the model group callers ask for.")
      .max(200)
      .refine((v) => !/\s/.test(v), { message: "No spaces." })
      .refine((v) => !v.startsWith("team:"), { message: "That is how teams' own models are named." })
      .refine((v) => (v.match(/\*/g) ?? []).length <= 1, { message: "One * at most." }),
    provider: z.string().min(1, "Choose a provider."),
    model: z.string().trim().min(1, "The provider's name for the model.").max(256),
    api_base: z
      .string()
      .trim()
      .refine((v) => v === "" || /^https?:\/\/\S+$/.test(v), { message: "An http or https address." }),
    api_version: z.string().trim(),
    region: z.string().trim(),
    secrets: z.enum(["keep", "credential", "own", "none"]),
    credential: z.string(),
    api_key: z.string(),
    credentials: z.array(pair),
    mode: z.enum(["chat", "embedding", "rerank"]),
    weight: count.refine((v) => v !== "0", { message: "At least 1." }),
    order: count,
    rpm: count,
    tpm: count,
    max_parallel: count,
    timeout_ms: count,
    max_input_tokens: count,
    tags: z.array(z.string()),
    blocked: z.boolean(),
    base_model: z
      .string()
      .trim()
      .max(200)
      .refine((v) => !/\s/.test(v), { message: "No spaces." }),
    input_price: price,
    output_price: price,
    /** Its other prices, such as for cached tokens, kept as they are. */
    other_prices: z.record(z.string(), z.string()),
  })
  .refine((v) => !v.model.includes("*") || (v.model.trim() === "*" && v.model_group.includes("*")), {
    path: ["model"],
    message: "Only * on its own, and only in a group whose name has a *.",
  })
  .refine((v) => v.secrets !== "credential" || v.credential !== "", { path: ["credential"], message: "Choose a credential." })
  .refine((v) => v.credentials.every((c) => c.name && c.value), { path: ["credentials"], message: "Each credential needs a name and a value." });

export type ModelFormValues = z.infer<typeof schema>;

export function emptyModel(): ModelFormValues {
  return {
    model_group: "",
    provider: "",
    model: "",
    api_base: "",
    api_version: "",
    region: "",
    secrets: "own",
    credential: "",
    api_key: "",
    credentials: [],
    mode: "chat",
    weight: "",
    order: "",
    rpm: "",
    tpm: "",
    max_parallel: "",
    timeout_ms: "",
    max_input_tokens: "",
    tags: [],
    blocked: false,
    base_model: "",
    input_price: "",
    output_price: "",
    other_prices: {},
  };
}

const str = (v: number | null | undefined) => (v == null ? "" : String(v));

export function modelValues(m: StoredModel): ModelFormValues {
  return {
    ...emptyModel(),
    model_group: m.model_group,
    provider: m.provider,
    model: m.model,
    api_base: m.api_base ?? "",
    api_version: m.api_version ?? "",
    region: m.region ?? "",
    // Secrets are never sent back, so editing keeps them unless replaced.
    secrets: "keep",
    mode: m.mode as ModelFormValues["mode"],
    weight: str(m.weight),
    order: str(m.order_index),
    rpm: str(m.rpm),
    tpm: str(m.tpm),
    max_parallel: str(m.max_parallel),
    timeout_ms: str(m.timeout_ms),
    max_input_tokens: str(m.max_input_tokens),
    tags: m.tags,
    blocked: m.blocked,
    base_model: m.base_model ?? "",
    input_price: m.prices?.input_cost_per_token ?? "",
    output_price: m.prices?.output_cost_per_token ?? "",
    other_prices: Object.fromEntries(Object.entries(m.prices ?? {}).filter(([k]) => k !== "input_cost_per_token" && k !== "output_cost_per_token")),
  };
}

/** Its own prices as the API takes them: those given here and the others it had. */
export function pricesOf(v: ModelFormValues): Record<string, string> {
  const out = { ...v.other_prices };
  if (v.input_price) out.input_cost_per_token = v.input_price;
  if (v.output_price) out.output_cost_per_token = v.output_price;
  return out;
}

const num = (v: string) => (v === "" ? null : Number(v));
const opt = (v: string) => (v === "" ? null : v);

function secretsOf(v: ModelFormValues): Pick<Body, "credential" | "api_key" | "credentials"> {
  switch (v.secrets) {
    case "credential":
      return { credential: v.credential };
    case "own":
      return { api_key: opt(v.api_key), credentials: Object.fromEntries(v.credentials.map((c) => [c.name, c.value])) };
    default:
      return {};
  }
}

export function createBody(v: ModelFormValues): Body {
  return {
    model_group: v.model_group,
    provider: v.provider,
    model: v.model,
    api_base: opt(v.api_base),
    api_version: opt(v.api_version),
    region: opt(v.region),
    ...secretsOf(v),
    mode: v.mode,
    weight: num(v.weight),
    order: num(v.order),
    rpm: num(v.rpm),
    tpm: num(v.tpm),
    max_parallel: num(v.max_parallel),
    timeout_ms: num(v.timeout_ms),
    max_input_tokens: num(v.max_input_tokens),
    tags: v.tags,
    blocked: v.blocked,
    base_model: opt(v.base_model),
    prices: pricesOf(v),
  };
}

/** What changed, with `null` for what was emptied: the API keeps what is left out. */
export function patchBody(v: ModelFormValues, was: ModelFormValues): Schemas["StoredModelPatchBody"] {
  const out: Schemas["StoredModelPatchBody"] = {};
  if (v.model_group !== was.model_group) out.model_group = v.model_group;
  if (v.model !== was.model) out.model = v.model;
  if (v.mode !== was.mode) out.mode = v.mode;
  for (const k of ["api_base", "api_version", "region"] as const) if (v[k] !== was[k]) out[k] = opt(v[k]);
  for (const k of ["rpm", "tpm", "max_parallel", "timeout_ms", "max_input_tokens"] as const) {
    if (v[k] !== was[k]) out[k] = num(v[k]);
  }
  // Weight and order cannot be emptied, only changed.
  if (v.weight !== was.weight && v.weight !== "") out.weight = Number(v.weight);
  if (v.order !== was.order && v.order !== "") out.order = Number(v.order);
  if (JSON.stringify(v.tags) !== JSON.stringify(was.tags)) out.tags = v.tags;
  if (v.blocked !== was.blocked) out.blocked = v.blocked;
  if (v.base_model !== was.base_model) out.base_model = opt(v.base_model);
  if (v.input_price !== was.input_price || v.output_price !== was.output_price) out.prices = pricesOf(v);
  if (v.secrets === "credential") out.credential = v.credential;
  if (v.secrets === "own") Object.assign(out, secretsOf(v));
  // An empty set of credentials removes them, for a provider that needs none.
  if (v.secrets === "none") out.credentials = {};
  return out;
}

type TestResult = Schemas["TestResult"];

export function TestOutcome({ result }: { result: TestResult }) {
  return result.ok ? (
    <Alert>
      <CircleCheckIcon className="text-success" />
      <AlertDescription>The model answered in {Math.round(result.latency_ms ?? 0)} ms.</AlertDescription>
    </Alert>
  ) : (
    <Alert variant="destructive">
      <CircleXIcon />
      <AlertDescription className="break-words">{result.error ?? "It did not answer."}</AlertDescription>
    </Alert>
  );
}

export function ModelForm({
  mode,
  initial,
  current,
  submitLabel,
  onSubmit,
  onCancel,
}: {
  mode: "create" | "edit";
  initial: ModelFormValues;
  /** When editing: the model as saved, to say where its credentials come from now. */
  current?: StoredModel;
  submitLabel: string;
  onSubmit: (values: ModelFormValues) => Promise<void>;
  onCancel?: () => void;
}) {
  const form = useForm<ModelFormValues>({ resolver: zodResolver(schema), defaultValues: initial });
  const { errors, isSubmitting } = form.formState;
  const extra = useFieldArray({ control: form.control, name: "credentials" });
  const [test, setTest] = useState<TestResult | null>(null);
  const [testing, setTesting] = useState(false);
  const provider = form.watch("provider");
  const secrets = form.watch("secrets");

  const providers = useQuery({ queryKey: ["providers"], queryFn: () => data(api.GET("/admin/v1/providers")) });
  const credentials = useQuery({
    queryKey: ["credentials", "all"],
    queryFn: () => data(api.GET("/admin/v1/credentials", { params: { query: { limit: "200" } } })),
  });
  const info = providers.data?.data.find((p) => p.id === provider);
  const usable = (credentials.data?.data ?? []).filter((c) => !c.provider || c.provider === provider);
  const credentialName = (id?: string | null) => credentials.data?.data.find((c) => c.id === id)?.name;

  async function runTest() {
    setTest(null);
    const valid = await form.trigger();
    if (!valid) return;
    setTesting(true);
    try {
      const v = form.getValues();
      const result =
        mode === "edit" && current && v.secrets === "keep"
          ? await data(api.POST("/admin/v1/stored_models/{id}:test", { params: { path: { id: current.id } } }))
          : await data(api.POST("/admin/v1/stored_models:test", { body: createBody(v) }));
      setTest(result);
    } catch (e) {
      setTest({ ok: false, error: e instanceof Error ? e.message : "The test could not run.", latency_ms: null });
    } finally {
      setTesting(false);
    }
  }

  return (
    <form className="grid gap-5" onSubmit={form.handleSubmit(onSubmit)} noValidate>
      <div className="grid gap-4 sm:grid-cols-2">
        <Field id="m-group" label="Model group" hint="What callers ask for. A group the config file has gains this deployment. With a *, such as openai/*, it answers every name that matches." error={errors.model_group?.message}>
          <Input placeholder="gpt-4o" {...described("m-group", errors.model_group?.message, true)} {...form.register("model_group")} />
        </Field>
        <Field id="m-provider" label="Provider" error={errors.provider?.message}>
          <Controller
            control={form.control}
            name="provider"
            render={({ field }) => (
              <Select value={field.value} onValueChange={field.onChange} disabled={mode === "edit"}>
                <SelectTrigger id="m-provider" aria-invalid={errors.provider ? true : undefined}>
                  <SelectValue placeholder={providers.isPending ? "Loading…" : "Choose a provider"} />
                </SelectTrigger>
                <SelectContent>
                  {(providers.data?.data ?? []).map((p) => (
                    <SelectItem key={p.id} value={p.id}>
                      {p.id}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            )}
          />
        </Field>
        <Field id="m-model" label="The provider's model" hint="As the provider names it. In a group with a *, * sends the part the caller's * stood for." error={errors.model?.message}>
          <Input placeholder="gpt-4o-2024-08-06" {...described("m-model", errors.model?.message, true)} {...form.register("model")} />
        </Field>
        <Field id="m-mode" label="Serves">
          <Controller
            control={form.control}
            name="mode"
            render={({ field }) => (
              <Select value={field.value} onValueChange={field.onChange}>
                <SelectTrigger id="m-mode">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="chat">Chat and completions</SelectItem>
                  <SelectItem value="embedding">Embeddings</SelectItem>
                  <SelectItem value="rerank">Reranking</SelectItem>
                </SelectContent>
              </Select>
            )}
          />
        </Field>
        <Field
          id="m-base"
          label="Address"
          hint={info && !info.default_address_is_public ? "This provider usually needs one: where the server is." : "Optional: the provider's own address is used otherwise."}
          error={errors.api_base?.message}
        >
          <Input placeholder="https://…" {...described("m-base", errors.api_base?.message, true)} {...form.register("api_base")} />
        </Field>
        <div className="grid grid-cols-2 gap-4">
          <Field id="m-region" label="Region" hint="Optional.">
            <Input placeholder="us-east-1" {...described("m-region", undefined, true)} {...form.register("region")} />
          </Field>
          <Field id="m-version" label="API version" hint="Optional.">
            <Input placeholder="2024-10-21" {...described("m-version", undefined, true)} {...form.register("api_version")} />
          </Field>
        </div>
      </div>

      <fieldset className="grid gap-3 rounded-lg border p-4">
        <legend className="px-1 text-sm font-medium">Credentials</legend>
        <Controller
          control={form.control}
          name="secrets"
          render={({ field }) => (
            <div role="radiogroup" aria-label="Where its credentials come from" className="flex flex-wrap gap-4 text-sm">
              {(
                [
                  ...(mode === "edit" ? [["keep", "Keep as they are"]] : []),
                  ["credential", "A saved credential"],
                  ["own", "Its own"],
                  ...(info && !info.requires_credentials ? [["none", "None needed"]] : []),
                ] as [ModelFormValues["secrets"], string][]
              ).map(([value, label]) => (
                <label key={value} className="flex items-center gap-2">
                  <input type="radio" name="secrets" value={value} checked={field.value === value} onChange={() => field.onChange(value)} className="accent-primary" />
                  {label}
                </label>
              ))}
            </div>
          )}
        />
        {secrets === "keep" && current && (
          <p className="text-sm text-muted-foreground">
            {current.credential_id
              ? `Uses the credential ${credentialName(current.credential_id) ?? current.credential_id}.`
              : current.has_own_secrets
                ? `Has its own: ${[current.has_api_key && "an API key", ...current.credential_names].filter(Boolean).join(", ")}.`
                : "Has none."}
          </p>
        )}
        {secrets === "credential" && (
          <Field id="m-credential" label="Credential" error={errors.credential?.message} hint={usable.length === 0 ? "None saved for this provider yet: add one under Credentials." : undefined}>
            <Controller
              control={form.control}
              name="credential"
              render={({ field }) => (
                <Select value={field.value} onValueChange={field.onChange}>
                  <SelectTrigger id="m-credential" aria-invalid={errors.credential ? true : undefined}>
                    <SelectValue placeholder="Choose one" />
                  </SelectTrigger>
                  <SelectContent>
                    {usable.map((c) => (
                      <SelectItem key={c.id} value={c.name}>
                        {c.name}
                        {c.provider ? ` (${c.provider})` : ""}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              )}
            />
          </Field>
        )}
        {secrets === "own" && (
          <div className="grid gap-3">
            <Field id="m-key" label="API key" hint={mode === "edit" ? "Replaces what it has." : "Shown never again once saved."}>
              <Input type="password" autoComplete="off" {...described("m-key", undefined, true)} {...form.register("api_key")} />
            </Field>
            {extra.fields.map((f, i) => (
              <div key={f.id} className="flex items-end gap-2">
                <Field id={`m-cred-name-${i}`} label="Name">
                  <Controller
                    control={form.control}
                    name={`credentials.${i}.name`}
                    render={({ field }) => (
                      <Select value={field.value} onValueChange={field.onChange}>
                        <SelectTrigger id={`m-cred-name-${i}`} className="w-56">
                          <SelectValue placeholder="Choose" />
                        </SelectTrigger>
                        <SelectContent>
                          {CREDENTIAL_NAMES.map((n) => (
                            <SelectItem key={n} value={n}>
                              {n}
                            </SelectItem>
                          ))}
                        </SelectContent>
                      </Select>
                    )}
                  />
                </Field>
                <div className="flex-1">
                  <Field id={`m-cred-value-${i}`} label="Value">
                    <Input type="password" autoComplete="off" {...form.register(`credentials.${i}.value`)} id={`m-cred-value-${i}`} />
                  </Field>
                </div>
                <Button type="button" variant="ghost" size="icon" aria-label="Remove this credential" onClick={() => extra.remove(i)}>
                  <Trash2Icon />
                </Button>
              </div>
            ))}
            {errors.credentials?.message && (
              <p role="alert" className="text-xs text-destructive">
                {errors.credentials.message}
              </p>
            )}
            <Button type="button" variant="outline" size="sm" className="w-fit" onClick={() => extra.append({ name: "", value: "" })}>
              <PlusIcon /> Add a credential value
            </Button>
          </div>
        )}
      </fieldset>

      <div className="grid gap-4 sm:grid-cols-4">
        {(
          [
            ["weight", "Weight", "Share of the group's requests."],
            ["order", "Order", "Lower is tried first."],
            ["rpm", "Requests a minute", "Empty: no limit."],
            ["tpm", "Tokens a minute", "Empty: no limit."],
            ["max_parallel", "At once", "Empty: no limit."],
            ["timeout_ms", "Timeout (ms)", "Empty: the default."],
            ["max_input_tokens", "Context window", "Tokens; for routing checks."],
          ] as const
        ).map(([name, label, hint]) => (
          <Field key={name} id={`m-${name}`} label={label} hint={hint} error={errors[name]?.message}>
            <Input inputMode="numeric" {...described(`m-${name}`, errors[name]?.message, true)} {...form.register(name)} />
          </Field>
        ))}
      </div>

      <fieldset className="grid gap-4 sm:grid-cols-3">
        <legend className="mb-2 text-sm font-medium">Price</legend>
        <Field id="m-base_model" label="Priced as" hint="A catalog model, where the model is a name of your own." error={errors.base_model?.message}>
          <Input placeholder="gpt-4o-mini" {...described("m-base_model", errors.base_model?.message, true)} {...form.register("base_model")} />
        </Field>
        <Field id="m-input_price" label="Input, per token (USD)" hint="Empty: the catalog's." error={errors.input_price?.message}>
          <Input inputMode="decimal" placeholder="0.0000025" {...described("m-input_price", errors.input_price?.message, true)} {...form.register("input_price")} />
        </Field>
        <Field id="m-output_price" label="Output, per token (USD)" hint="Empty: the catalog's." error={errors.output_price?.message}>
          <Input inputMode="decimal" placeholder="0.00001" {...described("m-output_price", errors.output_price?.message, true)} {...form.register("output_price")} />
        </Field>
      </fieldset>

      <Field id="m-tags" label="Tags" hint="For routing by tag.">
        <Controller control={form.control} name="tags" render={({ field }) => <ListInput id="m-tags" value={field.value} onChange={field.onChange} describedBy="m-tags-hint" />} />
      </Field>

      <div className="flex items-center gap-2">
        <Controller control={form.control} name="blocked" render={({ field }) => <Checkbox id="m-blocked" checked={field.value} onCheckedChange={(v) => field.onChange(v === true)} />} />
        <Label htmlFor="m-blocked">Blocked: saved, but takes no requests</Label>
      </div>

      {test && <TestOutcome result={test} />}

      <div className="flex flex-wrap justify-between gap-2">
        <Button type="button" variant="outline" onClick={runTest} disabled={testing}>
          {testing ? <LoaderCircleIcon className="animate-spin" /> : <PlugZapIcon />} Test the connection
        </Button>
        <div className="flex gap-2">
          {onCancel && (
            <Button type="button" variant="outline" onClick={onCancel}>
              Cancel
            </Button>
          )}
          <Button type="submit" disabled={isSubmitting}>
            {isSubmitting && <LoaderCircleIcon className="animate-spin" />} {submitLabel}
          </Button>
        </div>
      </div>
    </form>
  );
}
