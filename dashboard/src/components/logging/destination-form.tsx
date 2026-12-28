"use client";

import { LoaderCircleIcon, PlusIcon, XIcon } from "lucide-react";
import { useState, type ReactNode } from "react";
import { toast } from "sonner";
import { EntityPicker, type Entity } from "@/components/entity-picker";
import { described, Field } from "@/components/forms/field";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { EMPTY_FORM, formOf, hiddenSecrets, KINDS, problems, settingsOf, type Destination, type DestinationForm, type OwnerType } from "@/lib/logging";

function Box({ id, checked, onChange, children, hint }: { id: string; checked: boolean; onChange: (v: boolean) => void; children: ReactNode; hint?: string }) {
  return (
    <div className="flex items-start gap-2">
      <Checkbox id={id} checked={checked} onCheckedChange={(v) => onChange(v === true)} aria-describedby={hint ? `${id}-hint` : undefined} className="mt-0.5" />
      <div className="grid gap-0.5">
        <Label htmlFor={id} className="font-normal">
          {children}
        </Label>
        {hint && (
          <p id={`${id}-hint`} className="text-xs text-muted-foreground">
            {hint}
          </p>
        )}
      </div>
    </div>
  );
}

const OWNER_LABEL: Record<OwnerType, string> = {
  instance: "Every request",
  organization: "An organization's requests",
  team: "A team's requests",
};

/**
 * Adds a destination, or replaces one's settings. What the gateway never shows (keys, tokens,
 * header values, a webhook's path) is asked for again, since saving replaces the destination whole.
 */
export function DestinationFormBody({ view, onSaved }: { view?: Destination; onSaved: (saved: Destination) => void }) {
  const { can, canAt } = useSession();
  const secrets = view ? hiddenSecrets(view) : [];
  const [f, setF] = useState<DestinationForm>(view ? formOf(view) : EMPTY_FORM);
  const instance = canAt("logs:write", { type: "instance" });
  const [ownerType, setOwnerType] = useState<OwnerType>(instance ? "instance" : "team");
  const [owner, setOwner] = useState<Entity | null>(null);
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const set = <K extends keyof DestinationForm>(k: K, v: DestinationForm[K]) => setF((x) => ({ ...x, [k]: v }));
  const errors = tried ? problems(f, f.kind === view?.kind ? secrets : []) : {};
  const ownerError = tried && !view && ownerType !== "instance" && !owner ? "Choose whose requests." : undefined;

  const text = (id: keyof DestinationForm, label: string, hint?: string, placeholder?: string) => (
    <Field id={`d-${id}`} label={label} hint={hint} error={errors[id]}>
      <Input {...described(`d-${id}`, errors[id], !!hint)} value={f[id] as string} placeholder={placeholder} autoComplete="off" onChange={(e) => set(id, e.target.value as never)} />
    </Field>
  );
  const secret = (id: keyof DestinationForm, label: string, hint?: string) => (
    <Field id={`d-${id}`} label={label} hint={hint} error={errors[id]}>
      <Input {...described(`d-${id}`, errors[id], !!hint)} type="password" autoComplete="new-password" value={f[id] as string} onChange={(e) => set(id, e.target.value as never)} />
    </Field>
  );

  async function save() {
    setTried(true);
    if (Object.keys(problems(f, f.kind === view?.kind ? secrets : [])).length > 0) return;
    if (!view && ownerType !== "instance" && !owner) return;
    setBusy(true);
    try {
      const destination = settingsOf(f);
      const saved = view
        ? await data(api.PUT("/admin/v1/log_destinations/{id}", { params: { path: { id: view.id } }, body: { destination } as never }))
        : await data(
            api.POST("/admin/v1/log_destinations", {
              body: (ownerType === "instance" ? { owner_type: "instance", destination } : { owner_type: ownerType, owner_id: owner!.entity_id, destination }) as never,
            }),
          );
      toast.success(view ? "Destination saved" : "Destination added");
      onSaved(saved as unknown as Destination);
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not save the destination");
    } finally {
      setBusy(false);
    }
  }

  const headers = (
    <Field id="d-headers" label="Headers" hint="Sent with every batch, such as an authorization header. Kept secret like a password." error={errors.headers}>
      <div className="grid gap-2" aria-describedby={errors.headers ? "d-headers-error" : "d-headers-hint"}>
        {f.headers.map((h, i) => (
          <div key={i} className="flex gap-2">
            <Input aria-label={`Header ${i + 1} name`} value={h.name} placeholder="authorization" autoComplete="off" onChange={(e) => set("headers", f.headers.map((x, j) => (j === i ? { ...x, name: e.target.value } : x)))} />
            <Input aria-label={`Header ${i + 1} value`} type="password" autoComplete="new-password" value={h.value} onChange={(e) => set("headers", f.headers.map((x, j) => (j === i ? { ...x, value: e.target.value } : x)))} />
            <Button type="button" variant="ghost" size="icon" aria-label={`Remove header ${i + 1}`} onClick={() => set("headers", f.headers.filter((_, j) => j !== i))}>
              <XIcon />
            </Button>
          </div>
        ))}
        <Button type="button" variant="outline" size="sm" className="justify-self-start" onClick={() => set("headers", [...f.headers, { name: "", value: "" }])}>
          <PlusIcon /> Add a header
        </Button>
      </div>
    </Field>
  );

  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={(e) => {
        e.preventDefault();
        void save();
      }}
    >
      {!view && (
        <div className="grid gap-3">
          <Field id="d-owner" label="Sends" hint={ownerType === "instance" ? undefined : "An organization's or a team's destination must be at an address this gateway allows for them."}>
            <Select
              value={ownerType}
              onValueChange={(v) => {
                setOwnerType(v as OwnerType);
                setOwner(null);
              }}
            >
              <SelectTrigger id="d-owner" className="w-64">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {(["instance", "organization", "team"] as const)
                  .filter((o) => (o === "instance" ? instance : o === "organization" ? can("organizations:read") : can("teams:read")))
                  .map((o) => (
                    <SelectItem key={o} value={o}>
                      {OWNER_LABEL[o]}
                    </SelectItem>
                  ))}
              </SelectContent>
            </Select>
          </Field>
          {ownerType !== "instance" && (
            <div className="grid gap-1">
              <EntityPicker key={ownerType} value={owner} onChange={setOwner} types={[ownerType]} hideType idPrefix="d-owner-of" />
              {ownerError && (
                <p role="alert" className="text-xs text-destructive">
                  {ownerError}
                </p>
              )}
            </div>
          )}
        </div>
      )}
      <div className="grid gap-4 sm:grid-cols-2">
        {text("name", "Name", "Letters, digits, - and _; unique among its owner's.")}
        <Field id="d-kind" label="Kind">
          <Select value={f.kind} onValueChange={(v) => set("kind", v as DestinationForm["kind"])}>
            <SelectTrigger id="d-kind">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {KINDS.map((k) => (
                <SelectItem key={k.value} value={k.value}>
                  {k.label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </Field>
      </div>
      <p className="text-xs text-muted-foreground">{KINDS.find((k) => k.value === f.kind)?.hint}</p>

      {f.kind === "webhook" && (
        <>
          {text("url", "URL", secrets.includes("url") ? "Its path is never shown, since some services put a token there: type it again." : undefined, "https://")}
          {secret("signing_secret", "Signing secret", "Optional. Each batch is signed: x-llmvega-signature: t=<seconds>,v1=<HMAC-SHA256 of t.body>.")}
          {headers}
        </>
      )}
      {f.kind === "otlp" && (
        <>
          {text("endpoint", "Collector URL", "Its base URL; records go to /v1/logs under it.", "https://collector:4318")}
          {headers}
        </>
      )}
      {f.kind === "s3" && (
        <div className="grid gap-4 sm:grid-cols-2">
          {text("bucket", "Bucket")}
          {text("region", "Region", undefined, "us-east-1")}
          {text("store_endpoint", "Endpoint", "For a store other than AWS's, such as https://storage.googleapis.com.")}
          {text("prefix", "Prefix", "Where in the bucket entries go.")}
          {text("access_key_id", "Access key id", "Left out, the gateway's own AWS credentials are used.")}
          {secret("secret_access_key", "Secret access key")}
          {secret("session_token", "Session token", "Optional.")}
          <div className="self-end">
            <Box id="d-path_style" checked={f.path_style} onChange={(v) => set("path_style", v)} hint="As most stores other than AWS want.">
              Bucket in the path, not the host name
            </Box>
          </div>
        </div>
      )}
      {f.kind === "azure" && (
        <div className="grid gap-4 sm:grid-cols-2">
          {text("account", "Storage account")}
          {text("container", "Container")}
          {secret("access_key", "Access key", "The account's shared key. Or a shared access signature.")}
          {secret("sas_token", "Shared access signature", "Without the leading ?.")}
          {text("store_endpoint", "Endpoint", "For another cloud or an emulator.")}
          {text("prefix", "Prefix")}
        </div>
      )}
      {f.kind === "langfuse" && (
        <div className="grid gap-4 sm:grid-cols-2">
          {text("endpoint", "Langfuse address", "Optional: https://cloud.langfuse.com unless given, such as https://us.cloud.langfuse.com or your own.", "https://cloud.langfuse.com")}
          {text("public_key", "Public key", undefined, "pk-lf-…")}
          {secret("secret_key", "Secret key")}
        </div>
      )}
      {f.kind === "langsmith" && (
        <div className="grid gap-4 sm:grid-cols-2">
          {text("endpoint", "LangSmith API", "Optional: https://api.smith.langchain.com unless given.", "https://api.smith.langchain.com")}
          {secret("api_key", "API key")}
          {text("project", "Project", "Optional: default unless given.", "default")}
        </div>
      )}
      {f.kind === "datadog" && (
        <div className="grid gap-4 sm:grid-cols-2">
          {text("site", "Site", "Optional: datadoghq.com unless given.", "datadoghq.com")}
          {secret("api_key", "API key")}
          {text("service", "Service", "Optional: llmvega unless given.", "llmvega")}
          {text("dd_tags", "Tags", "Optional, separated by commas, such as env:prod.")}
          {text("endpoint", "Intake", "Optional, in place of the site's: a Datadog Agent or pipeline worker.")}
        </div>
      )}

      <div className="grid gap-3">
        <Box id="d-enabled" checked={f.enabled} onChange={(v) => set("enabled", v)}>
          On
        </Box>
        <Box id="d-redact" checked={f.redact_identities} onChange={(v) => set("redact_identities", v)} hint="Key, user and end-user identifiers and the client's address are left out.">
          Leave out who asked
        </Box>
        <Box id="d-bodies" checked={f.include_bodies} onChange={(v) => set("include_bodies", v)} hint="Only where the gateway keeps them, and you may read them.">
          Send what was asked and answered
        </Box>
      </div>
      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />}
          {view ? "Save" : "Add destination"}
        </Button>
      </div>
    </form>
  );
}
