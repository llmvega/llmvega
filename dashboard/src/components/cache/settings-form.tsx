"use client";

import { LoaderCircleIcon } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { described, Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { api, data } from "@/lib/api/client";
import { BACKENDS, CACHEABLE_CALLS, formOf, hiddenSecrets, problems, settingsOf, type CacheForm, type CacheView } from "@/lib/cache";
import { CALL_TYPE_LABEL } from "@/lib/policies";

const CALL_LABEL: Record<string, string> = { ...CALL_TYPE_LABEL, transcription: "Transcription", moderation: "Moderation" };

function Box({ id, checked, onChange, children, hint }: { id: string; checked: boolean; onChange: (v: boolean) => void; children: React.ReactNode; hint?: string }) {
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

/**
 * Changes how the response cache is set up, on every instance, once the backend has been opened
 * and an entry written, read back and removed. Its secrets are never shown, so saving asks for
 * each of them again.
 */
export function CacheSettingsForm({ view, onSaved }: { view: CacheView; onSaved: (next: CacheView) => void }) {
  const secrets = hiddenSecrets(view);
  const [f, setF] = useState<CacheForm>(formOf(view));
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState<"test" | "save" | null>(null);
  const [tested, setTested] = useState<string | null>(null);
  const set = <K extends keyof CacheForm>(k: K, v: CacheForm[K]) => {
    setTested(null);
    setF((x) => ({ ...x, [k]: v }));
  };
  const errors = tried ? problems(f, f.backend === view.backend ? secrets : []) : {};
  const ok = () => Object.keys(problems(f, f.backend === view.backend ? secrets : [])).length === 0;
  const secret = (id: keyof CacheForm, label: string, hint?: string) => (
    <Field id={`c-${id}`} label={label} hint={hint} error={errors[id]}>
      <Input {...described(`c-${id}`, errors[id], !!hint)} type="password" autoComplete="new-password" value={f[id] as string} onChange={(e) => set(id, e.target.value as never)} />
    </Field>
  );
  const text = (id: keyof CacheForm, label: string, hint?: string, placeholder?: string) => (
    <Field id={`c-${id}`} label={label} hint={hint} error={errors[id]}>
      <Input {...described(`c-${id}`, errors[id], !!hint)} value={f[id] as string} placeholder={placeholder} onChange={(e) => set(id, e.target.value as never)} autoComplete="off" />
    </Field>
  );

  async function test() {
    setTried(true);
    if (!ok()) return;
    setBusy("test");
    try {
      const r = (await data(api.POST("/admin/v1/cache/settings/test", { body: settingsOf(f) as never }))) as { backend: string; ok: boolean; elapsed_ms: number };
      setTested(r.ok ? `It works: an entry was written, read back and removed in ${r.elapsed_ms.toFixed(1)} ms.` : "It answered, but what was read back was not what was written.");
    } catch (e) {
      setTested(e instanceof Error ? `It does not work: ${e.message}` : "It does not work.");
    } finally {
      setBusy(null);
    }
  }

  async function save() {
    setTried(true);
    if (!ok()) return;
    setBusy("save");
    try {
      const next = (await data(api.PUT("/admin/v1/cache/settings", { body: settingsOf(f) as never }))) as unknown as CacheView;
      toast.success("Saved: every instance uses these from now");
      onSaved(next);
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not save them.");
    } finally {
      setBusy(null);
    }
  }

  return (
    <form className="grid gap-6" noValidate onSubmit={(e) => e.preventDefault()}>
      <Box id="c-enabled" checked={f.enabled} onChange={(v) => set("enabled", v)} hint="Answers to identical requests are kept and given again, without calling a model or paying for it.">
        Cache answers
      </Box>
      {f.enabled && (
        <>
          <div className="grid gap-4 sm:grid-cols-2">
            <Field id="c-backend" label="Kept" hint={BACKENDS.find((b) => b.value === f.backend)?.hint}>
              <Select value={f.backend} onValueChange={(v) => set("backend", v as CacheForm["backend"])}>
                <SelectTrigger id="c-backend" aria-describedby="c-backend-hint">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {BACKENDS.map((b) => (
                    <SelectItem key={b.value} value={b.value}>
                      {b.label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Field>
            <Field id="c-mode" label="Which requests" hint={f.mode === "default_on" ? "Every request, unless it asks not to be." : "Only requests that ask with use-cache."}>
              <Select value={f.mode} onValueChange={(v) => set("mode", v as CacheForm["mode"])}>
                <SelectTrigger id="c-mode" aria-describedby="c-mode-hint">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="default_on">All, unless they opt out</SelectItem>
                  <SelectItem value="default_off">Only those that opt in</SelectItem>
                </SelectContent>
              </Select>
            </Field>
          </div>

          {f.backend === "redis" && (
            <fieldset className="grid gap-4 rounded-lg border p-4">
              <legend className="px-1 text-sm font-medium">Redis</legend>
              <Field id="c-redis_mode" label="Set up as">
                <Select value={f.redis_mode} onValueChange={(v) => set("redis_mode", v as CacheForm["redis_mode"])}>
                  <SelectTrigger id="c-redis_mode" className="w-56">
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="standalone">One server</SelectItem>
                    <SelectItem value="sentinel">Sentinel</SelectItem>
                    <SelectItem value="cluster">Cluster</SelectItem>
                  </SelectContent>
                </Select>
              </Field>
              <Field
                id="c-redis_urls"
                label={f.redis_mode === "sentinel" ? "Sentinels" : f.redis_mode === "cluster" ? "Nodes" : "Server"}
                hint={
                  secrets.includes("redis_urls") && f.backend === view.backend
                    ? "Type the addresses again, with their passwords: they are never shown."
                    : f.redis_mode === "standalone"
                      ? "redis:// or rediss://. Empty: the gateway's own Redis server."
                      : "redis:// or rediss:// addresses, with their own credentials."
                }
                error={errors.redis_urls}
              >
                <ListInput id="c-redis_urls" value={f.redis_urls} onChange={(v) => set("redis_urls", v)} invalid={!!errors.redis_urls} describedBy="c-redis_urls-hint" placeholder="redis://cache:6379" />
              </Field>
              {f.redis_mode === "sentinel" && (
                <div className="grid gap-4 sm:grid-cols-2">
                  {text("redis_master_name", "Master's name")}
                  {text("redis_username", "Master's user name", "Optional.")}
                  {secret("redis_password", "Master's password", "Optional.")}
                  <Box id="c-redis_tls" checked={f.redis_tls} onChange={(v) => set("redis_tls", v)}>
                    Reach the master over TLS
                  </Box>
                </div>
              )}
              {f.redis_mode !== "sentinel" && text("redis_ca_file", "Certificate authority file", "Optional: a PEM file on each instance, to trust for TLS instead of the system's.")}
            </fieldset>
          )}
          {f.backend === "disk" && text("disk_path", "Directory", "On each instance.", "/var/cache/llmvega")}
          {f.backend === "s3" && (
            <fieldset className="grid gap-4 rounded-lg border p-4 sm:grid-cols-2">
              <legend className="px-1 text-sm font-medium">The bucket</legend>
              {text("s3_bucket", "Bucket")}
              {text("s3_region", "Region", undefined, "us-east-1")}
              {text("s3_endpoint", "Address", "For a store other than AWS's.", "https://storage.googleapis.com")}
              {text("s3_prefix", "Inside the bucket under", "Optional.")}
              {text("s3_access_key_id", "Access key ID", "Empty: the AWS_ variables of each instance.")}
              {secret("s3_secret_access_key", "Secret access key")}
              {secret("s3_session_token", "Session token", "Optional.")}
              <Box id="c-s3_path_style" checked={f.s3_path_style} onChange={(v) => set("s3_path_style", v)} hint="As most stores other than AWS's want.">
                Name the bucket in the path
              </Box>
            </fieldset>
          )}
          {f.backend === "azure" && (
            <fieldset className="grid gap-4 rounded-lg border p-4 sm:grid-cols-2">
              <legend className="px-1 text-sm font-medium">The container</legend>
              {text("azure_account", "Storage account")}
              {text("azure_container", "Container")}
              {secret("azure_access_key", "Access key", "Or a shared access signature.")}
              {secret("azure_sas_token", "Shared access signature", "Without the leading ?.")}
              {text("azure_endpoint", "Address", "For another cloud, or an emulator.")}
              {text("azure_prefix", "Inside the container under", "Optional.")}
            </fieldset>
          )}

          <fieldset className="grid gap-3">
            <legend className="mb-2 text-sm font-medium">What is cached</legend>
            <div className="grid gap-2 sm:grid-cols-3">
              {CACHEABLE_CALLS.map((c) => (
                <Box key={c} id={`c-call-${c}`} checked={f.call_types.includes(c)} onChange={(on) => set("call_types", on ? [...f.call_types, c] : f.call_types.filter((x) => x !== c))}>
                  {CALL_LABEL[c] ?? c}
                </Box>
              ))}
            </div>
            {errors.call_types && (
              <p role="alert" className="text-xs text-destructive">
                {errors.call_types}
              </p>
            )}
          </fieldset>
          <div className="grid gap-4 sm:grid-cols-3">
            {text("ttl_secs", "Kept for (seconds)")}
            {text("max_ttl_secs", "Longest a request or policy may ask (seconds)")}
            {text("max_entry_mb", "Largest answer kept (MB)")}
            {(f.backend === "memory" || f.backend === "disk") && text("max_mb", "Room on each instance (MB)")}
            {text("lookup_timeout_ms", "Wait for the cache (ms)", "Longer, and a lookup counts as a miss.")}
          </div>
          <div className="grid gap-3">
            <Box id="c-encrypt" checked={f.encrypt} onChange={(v) => set("encrypt", v)} hint="With a key only the gateway has. The in-memory cache never leaves the process.">
              Encrypt what is kept outside the gateway
            </Box>
            <Box
              id="c-shared"
              checked={f.shared_namespace}
              onChange={(v) => set("shared_namespace", v)}
              hint="Saves more, but one tenant could tell by how fast it is answered what another has asked. A team's own models are never shared."
            >
              Share answers between tenants
            </Box>
          </div>
        </>
      )}
      <div className="flex flex-wrap items-center justify-end gap-3">
        <span className="text-sm" aria-live="polite" data-testid="cache-tested">
          {tested}
        </span>
        {f.enabled && (
          <Button type="button" variant="outline" onClick={test} disabled={busy !== null}>
            {busy === "test" && <LoaderCircleIcon className="animate-spin" />} Try these settings
          </Button>
        )}
        <Button type="button" onClick={save} disabled={busy !== null}>
          {busy === "save" && <LoaderCircleIcon className="animate-spin" />} Save
        </Button>
      </div>
    </form>
  );
}
