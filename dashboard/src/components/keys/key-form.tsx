"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { useQuery } from "@tanstack/react-query";
import { ChevronRightIcon, LoaderCircleIcon } from "lucide-react";
import { useState } from "react";
import { Controller, useForm } from "react-hook-form";
import { z } from "zod";
import { described, Field } from "@/components/forms/field";
import { PersonSearch } from "@/components/entity-picker";
import { ListInput } from "@/components/forms/list-input";
import { storeBodiesOf, StoreBodiesSelect } from "@/components/forms/store-bodies";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { durationProblem, secondsToDuration } from "@/lib/durations";
import type { ApiKey } from "./status";

/** The cache controls a request may use (`CONTROLS` in crates/lv-gateway/src/cache.rs). */
export const CACHE_CONTROLS = ["no-cache", "no-store", "ttl", "s-maxage", "namespace", "use-cache"] as const;

const duration = z.string().trim().refine((v) => !durationProblem(v), { message: "Use a number and a unit, such as 90m, 12h, 30d or 2w." });
const expiry = z.string().trim().refine((v) => v === "never" || !durationProblem(v), { message: "Such as 30d, or never." });

const schema = z.object({
  name: z.string().trim().max(200, "At most 200 characters."),
  owner: z.enum(["me", "person", "service"]),
  /** With `owner: "person"`: whose key it is. */
  user_id: z.string(),
  team_id: z.string(),
  models: z.array(z.string()),
  inference: z.boolean(),
  admin: z.enum(["none", "read", "full"]),
  expires_in: expiry,
  rotation_interval: duration,
  rotation_grace: duration,
  allowed_ips: z.array(z.string()),
  enforced_params: z.array(z.string()),
  limit_cache_controls: z.boolean(),
  cache_controls: z.array(z.string()),
  store_bodies: z.enum(["default", "on", "off"]),
  aliases: z.string().refine((v) => aliasesOf(v) !== null, { message: "One per line: the name a client uses = the model it gets." }),
  metadata: z.string().refine((v) => metadataOf(v) !== null, { message: "Must be a JSON object, such as {\"owner\": \"search team\"}." }),
});
export type KeyFormValues = z.infer<typeof schema>;

/** `a = b` lines as an object, or null if a line is not one. */
export function aliasesOf(text: string): Record<string, string> | null {
  const out: Record<string, string> = {};
  for (const line of text.split("\n").map((l) => l.trim()).filter(Boolean)) {
    const at = line.indexOf("=");
    if (at <= 0) return null;
    const [from, to] = [line.slice(0, at).trim(), line.slice(at + 1).trim()];
    if (!from || !to) return null;
    out[from] = to;
  }
  return out;
}

export function metadataOf(text: string): Record<string, unknown> | null {
  if (!text.trim()) return {};
  try {
    const v: unknown = JSON.parse(text);
    return v && typeof v === "object" && !Array.isArray(v) ? (v as Record<string, unknown>) : null;
  } catch {
    return null;
  }
}

function ipProblem(entry: string) {
  // An address or a CIDR range, IPv4 or IPv6; the gateway checks it exactly.
  return /^[0-9a-fA-F:.]+(\/\d{1,3})?$/.test(entry) ? undefined : "An IP address or a range such as 10.0.0.0/8.";
}

function paramProblem(entry: string) {
  return entry.length <= 200 && entry.split(".").every(Boolean) ? undefined : "A parameter path such as metadata.user or temperature.";
}

export function emptyValues(): KeyFormValues {
  return {
    name: "",
    owner: "me",
    user_id: "",
    team_id: "",
    models: [],
    inference: true,
    admin: "none",
    expires_in: "",
    rotation_interval: "",
    rotation_grace: "",
    allowed_ips: [],
    enforced_params: [],
    limit_cache_controls: false,
    cache_controls: [],
    store_bodies: "default",
    aliases: "",
    metadata: "",
  };
}

export function valuesOf(key: ApiKey): KeyFormValues {
  return {
    ...emptyValues(),
    name: key.name ?? "",
    models: key.models,
    rotation_interval: secondsToDuration(key.rotation_interval_secs),
    rotation_grace: secondsToDuration(key.rotation_grace_secs),
    allowed_ips: key.allowed_ips,
    enforced_params: key.enforced_params,
    limit_cache_controls: key.allowed_cache_controls != null,
    cache_controls: key.allowed_cache_controls ?? [],
    store_bodies: storeBodiesOf(key.store_bodies),
    aliases: Object.entries((key.aliases ?? {}) as Record<string, string>).map(([a, b]) => `${a} = ${b}`).join("\n"),
    metadata: key.metadata && Object.keys(key.metadata as object).length ? JSON.stringify(key.metadata, null, 2) : "",
  };
}

export function createBody(v: KeyFormValues): Schemas["CreateKey"] {
  const scopes = [...(v.inference ? ["inference"] : []), ...(v.admin === "full" ? ["admin"] : v.admin === "read" ? ["admin:read"] : [])];
  return {
    name: v.name || null,
    service_account: v.owner === "service",
    ...(v.owner === "person" && v.user_id ? { user_id: v.user_id } : {}),
    team_id: v.team_id || null,
    models: v.models,
    scopes,
    expires_in: v.expires_in && v.expires_in !== "never" ? v.expires_in : null,
    rotation_interval: v.rotation_interval || null,
    rotation_grace: v.rotation_grace || null,
    allowed_ips: v.allowed_ips,
    enforced_params: v.enforced_params,
    allowed_cache_controls: v.limit_cache_controls ? v.cache_controls : null,
    store_bodies: v.store_bodies,
    aliases: aliasesOf(v.aliases) ?? {},
    metadata: metadataOf(v.metadata) ?? {},
  };
}

const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

/**
 * Only what changed: the gateway lets a key's owner rename, annotate and block it, but anything
 * that widens access needs `keys:write`, so unchanged fields must not be sent as if changed.
 */
export function updateBody(v: KeyFormValues, was: KeyFormValues): Schemas["UpdateKey"] {
  const body: Schemas["UpdateKey"] = {};
  // A name can be changed but not removed (`null` leaves it as it is).
  if (v.name && v.name !== was.name) body.name = v.name;
  if (!same(v.models, was.models)) body.models = v.models;
  if (v.expires_in === "never") body.expires_at = null;
  else if (v.expires_in) body.expires_in = v.expires_in;
  if (v.rotation_interval !== was.rotation_interval) body.rotation_interval = v.rotation_interval || null;
  if (v.rotation_grace && v.rotation_grace !== was.rotation_grace) body.rotation_grace = v.rotation_grace;
  if (!same(v.allowed_ips, was.allowed_ips)) body.allowed_ips = v.allowed_ips;
  if (!same(v.enforced_params, was.enforced_params)) body.enforced_params = v.enforced_params;
  const controls = (x: KeyFormValues) => (x.limit_cache_controls ? [...x.cache_controls].sort() : [...CACHE_CONTROLS]);
  // "Any control" is every control: the API has no way back to unset.
  if (!same(controls(v), controls(was))) body.allowed_cache_controls = controls(v);
  if (v.store_bodies !== was.store_bodies) body.store_bodies = v.store_bodies;
  const aliases = aliasesOf(v.aliases) ?? {};
  if (!same(aliases, aliasesOf(was.aliases) ?? {})) body.aliases = aliases;
  const metadata = metadataOf(v.metadata) ?? {};
  if (!same(metadata, metadataOf(was.metadata) ?? {})) body.metadata = metadata;
  return body;
}

export function KeyForm({
  mode,
  initial,
  submitLabel,
  onSubmit,
  onCancel,
}: {
  mode: "create" | "edit";
  initial: KeyFormValues;
  submitLabel: string;
  onSubmit: (values: KeyFormValues) => Promise<void>;
  onCancel?: () => void;
}) {
  const { can } = useSession();
  const [advanced, setAdvanced] = useState(mode === "edit");
  const form = useForm<KeyFormValues>({
    resolver: zodResolver(
      schema
        .refine((v) => v.inference || v.admin !== "none", { path: ["inference"], message: "A key needs at least one use." })
        .refine((v) => v.owner !== "person" || !!v.user_id, { path: ["user_id"], message: "Choose whose key it is." }),
    ),
    defaultValues: initial,
  });
  const { errors, isSubmitting } = form.formState;
  const owner = form.watch("owner");
  const limitControls = form.watch("limit_cache_controls");

  // Suggestions only: the gateway decides what a key may use.
  const models = useQuery({
    queryKey: ["models"],
    queryFn: () => data(api.GET("/admin/v1/models")),
    enabled: can("models:read"),
    retry: false,
  });
  const modelNames = [...new Set((models.data?.data ?? []).map((m) => m.model_group))].sort();
  const teams = useQuery({
    queryKey: ["teams", "all-for-picker"],
    queryFn: () => data(api.GET("/admin/v1/teams", { params: { query: { limit: "200" } } })),
    enabled: mode === "create" && can("teams:read"),
    retry: false,
  });

  return (
    <form className="grid gap-5" onSubmit={form.handleSubmit(onSubmit)} noValidate>
      <Field id="key-name" label="Name" hint={mode === "create" ? "So people can tell keys apart. Optional." : "Can be changed, not removed."} error={errors.name?.message}>
        <Input autoFocus={mode === "create"} placeholder="search-service-prod" {...described("key-name", errors.name?.message, true)} {...form.register("name")} />
      </Field>

      {mode === "create" && (
        <div className="grid gap-4 sm:grid-cols-2">
          <Field id="key-owner" label="Belongs to" hint={owner === "service" ? "Not to a person: it keeps working when people leave." : owner === "person" ? "Someone in its team or organization: it acts with their access." : "You: it acts with your access."}>
            <Controller
              control={form.control}
              name="owner"
              render={({ field }) => (
                <Select value={field.value} onValueChange={(v) => { field.onChange(v); if (v !== "me") form.setValue("admin", "none"); }}>
                  <SelectTrigger id="key-owner" aria-describedby="key-owner-hint">
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="me">Me</SelectItem>
                    {can("users:read") && <SelectItem value="person">Someone else</SelectItem>}
                    <SelectItem value="service">A service account</SelectItem>
                  </SelectContent>
                </Select>
              )}
            />
          </Field>
          {can("teams:read") && (
            <Field id="key-team" label="Team" hint="Its spend and limits count toward this team. Optional." error={errors.team_id?.message}>
              <Controller
                control={form.control}
                name="team_id"
                render={({ field }) => (
                  <Select value={field.value || "none"} onValueChange={(v) => field.onChange(v === "none" ? "" : v)}>
                    <SelectTrigger id="key-team" aria-describedby="key-team-hint">
                      <SelectValue placeholder={teams.isPending ? "Loading…" : "No team"} />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value="none">No team</SelectItem>
                      {(teams.data?.data ?? []).map((t) => (
                        <SelectItem key={t.id} value={t.id}>
                          {t.name}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                )}
              />
            </Field>
          )}
        </div>
      )}

      {mode === "create" && owner === "person" && (
        <div className="grid gap-1">
          <Controller control={form.control} name="user_id" render={({ field }) => <PersonSearch id="key-user" value={field.value} onChange={field.onChange} />} />
          {errors.user_id && (
            <p role="alert" className="text-xs text-destructive">
              {errors.user_id.message}
            </p>
          )}
        </div>
      )}

      <Field id="key-models" label="Models" hint="Model groups it may call. Empty: every model its owner may use.">
        <Controller
          control={form.control}
          name="models"
          render={({ field }) => (
            <ListInput id="key-models" value={field.value} onChange={field.onChange} suggestions={modelNames} placeholder="gpt-4o, claude-*" describedBy="key-models-hint" />
          )}
        />
      </Field>

      {mode === "create" && (
        <fieldset className="grid gap-3">
          <legend className="mb-1 text-sm font-medium">What it can do</legend>
          <div className="flex items-center gap-2">
            <Controller control={form.control} name="inference" render={({ field }) => <Checkbox id="key-inference" checked={field.value} onCheckedChange={(v) => field.onChange(v === true)} />} />
            <Label htmlFor="key-inference">Call models</Label>
          </div>
          {owner === "me" && (
            <Field id="key-admin" label="Manage the gateway" hint="With your own permissions, never more.">
              <Controller
                control={form.control}
                name="admin"
                render={({ field }) => (
                  <Select value={field.value} onValueChange={field.onChange}>
                    <SelectTrigger id="key-admin" aria-describedby="key-admin-hint" className="sm:max-w-64">
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value="none">No</SelectItem>
                      <SelectItem value="read">Read only</SelectItem>
                      <SelectItem value="full">Yes</SelectItem>
                    </SelectContent>
                  </Select>
                )}
              />
            </Field>
          )}
          {errors.inference && (
            <p role="alert" className="text-xs text-destructive">
              {errors.inference.message}
            </p>
          )}
        </fieldset>
      )}

      <div className="grid gap-4 sm:grid-cols-3">
        <Field id="key-expires" label={mode === "create" ? "Expires in" : "Expire in"} hint={mode === "create" ? "Such as 30d. Empty: never." : "From now, such as 30d, or never. Empty: unchanged."} error={errors.expires_in?.message}>
          <Input placeholder="30d" {...described("key-expires", errors.expires_in?.message, true)} {...form.register("expires_in")} />
        </Field>
        <Field id="key-rotation" label="Rotate every" hint="Needs key rotation set up in the config." error={errors.rotation_interval?.message}>
          <Input placeholder="90d" {...described("key-rotation", errors.rotation_interval?.message, true)} {...form.register("rotation_interval")} />
        </Field>
        <Field id="key-grace" label="Old secret works for" hint="After each rotation." error={errors.rotation_grace?.message}>
          <Input placeholder="1d" {...described("key-grace", errors.rotation_grace?.message, true)} {...form.register("rotation_grace")} />
        </Field>
      </div>

      <button type="button" onClick={() => setAdvanced((a) => !a)} className="flex items-center gap-1 text-sm font-medium" aria-expanded={advanced}>
        <ChevronRightIcon className={`size-4 transition-transform ${advanced ? "rotate-90" : ""}`} /> More settings
      </button>

      {advanced && (
        <div className="grid gap-5">
          <Field id="key-ips" label="Allowed IP addresses" hint="Requests from anywhere else are refused. Empty: anywhere.">
            <Controller control={form.control} name="allowed_ips" render={({ field }) => <ListInput id="key-ips" value={field.value} onChange={field.onChange} validate={ipProblem} placeholder="10.0.0.0/8" describedBy="key-ips-hint" />} />
          </Field>
          <Field id="key-aliases" label="Model aliases" hint="One per line: the name a client uses = the model it gets." error={errors.aliases?.message}>
            <Textarea className="font-mono" rows={3} placeholder="gpt-4 = gpt-4o" {...described("key-aliases", errors.aliases?.message, true)} {...form.register("aliases")} />
          </Field>
          <Field id="key-bodies" label="Prompts and answers in the request log" hint="Never keep them wins over its team's choice; a request can still ask to be left out.">
            <Controller control={form.control} name="store_bodies" render={({ field }) => <StoreBodiesSelect id="key-bodies" value={field.value} onChange={field.onChange} />} />
          </Field>
          <Field id="key-params" label="Required request fields" hint="Requests without these are refused, such as metadata.user.">
            <Controller control={form.control} name="enforced_params" render={({ field }) => <ListInput id="key-params" value={field.value} onChange={field.onChange} validate={paramProblem} placeholder="metadata.user" describedBy="key-params-hint" />} />
          </Field>
          <fieldset className="grid gap-2">
            <legend className="mb-1 text-sm font-medium">Cache controls</legend>
            <div className="flex items-center gap-2">
              <Controller control={form.control} name="limit_cache_controls" render={({ field }) => <Checkbox id="key-limit-cache" checked={field.value} onCheckedChange={(v) => field.onChange(v === true)} />} />
              <Label htmlFor="key-limit-cache">Allow only some of the cache controls a request can send</Label>
            </div>
            {limitControls && (
              <Controller
                control={form.control}
                name="cache_controls"
                render={({ field }) => (
                  <div className="flex flex-wrap gap-4 pl-6">
                    {CACHE_CONTROLS.map((c) => (
                      <div key={c} className="flex items-center gap-2">
                        <Checkbox
                          id={`cc-${c}`}
                          checked={field.value.includes(c)}
                          onCheckedChange={(on) => field.onChange(on === true ? [...field.value, c] : field.value.filter((x) => x !== c))}
                        />
                        <Label htmlFor={`cc-${c}`} className="font-mono text-xs">
                          {c}
                        </Label>
                      </div>
                    ))}
                  </div>
                )}
              />
            )}
          </fieldset>
          <Field id="key-metadata" label="Metadata" hint="A JSON object kept with the key and its requests." error={errors.metadata?.message}>
            <Textarea className="font-mono" rows={3} placeholder='{"owner": "search team"}' {...described("key-metadata", errors.metadata?.message, true)} {...form.register("metadata")} />
          </Field>
        </div>
      )}

      <div className="flex justify-end gap-2">
        {onCancel && (
          <Button type="button" variant="outline" onClick={onCancel}>
            Cancel
          </Button>
        )}
        <Button type="submit" disabled={isSubmitting}>
          {isSubmitting && <LoaderCircleIcon className="animate-spin" />} {submitLabel}
        </Button>
      </div>
    </form>
  );
}
