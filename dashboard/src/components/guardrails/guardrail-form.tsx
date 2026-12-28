"use client";

import { useQuery } from "@tanstack/react-query";
import { LoaderCircleIcon, PlusIcon, Trash2Icon } from "lucide-react";
import { useState } from "react";
import { described, Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { PHASE_HINT, PHASE_LABEL, PHASES, PII_ENTITIES, PII_LABEL, problems, type Action, type GuardrailForm as Form } from "@/lib/guardrails";

function Check({ id, checked, onChange, children, hint }: { id: string; checked: boolean; onChange: (v: boolean) => void; children: React.ReactNode; hint?: string }) {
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

function ActionSelect({ id, value, onChange, mask = true }: { id: string; value: Action; onChange: (v: Action) => void; mask?: boolean }) {
  return (
    <Select value={value} onValueChange={(v) => onChange(v as Action)}>
      <SelectTrigger id={id} className="w-40" aria-label="What it does">
        <SelectValue />
      </SelectTrigger>
      <SelectContent>
        <SelectItem value="block">Block</SelectItem>
        {mask && <SelectItem value="mask">Mask</SelectItem>}
      </SelectContent>
    </Select>
  );
}

/**
 * Adds a guardrail, or changes one added here. A service's header values and signing secret are
 * never shown, so changing one means typing them again.
 */
export function GuardrailForm({
  initial,
  editing,
  submit,
  submitLabel,
  forTeam = false,
}: {
  initial: Form;
  editing: boolean;
  submit: (f: Form) => Promise<void>;
  submitLabel: string;
  /** Asked for by a team: it applies only where the team attaches it, so not by itself. */
  forTeam?: boolean;
}) {
  const { can } = useSession();
  const [f, setF] = useState<Form>(initial);
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const set = <K extends keyof Form>(k: K, v: Form[K]) => setF((x) => ({ ...x, [k]: v }));
  const errors = tried ? problems(f) : {};
  const models = useQuery({ queryKey: ["models"], queryFn: () => data(api.GET("/admin/v1/models")), enabled: can("models:read"), retry: false });
  const modelNames = [...new Set((models.data?.data ?? []).map((m) => m.model_group))].sort();

  return (
    <form
      className="grid gap-6"
      noValidate
      onSubmit={async (e) => {
        e.preventDefault();
        setTried(true);
        if (Object.keys(problems(f)).length) return;
        setBusy(true);
        try {
          await submit(f);
        } finally {
          setBusy(false);
        }
      }}
    >
      <div className="grid gap-4 sm:grid-cols-2">
        <Field id="g-name" label="Name" hint={editing ? "Attachments and policies name it, so it stays." : "Letters, digits, - and _. Requests and policies name it."} error={errors.name}>
          <Input {...described("g-name", errors.name, true)} value={f.name} disabled={editing} onChange={(e) => set("name", e.target.value)} autoComplete="off" />
        </Field>
        <Field id="g-kind" label="Kind">
          <Select value={f.kind} onValueChange={(v) => set("kind", v as Form["kind"])} disabled={editing}>
            <SelectTrigger id="g-kind">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value="builtin">Built in: checks inside the gateway</SelectItem>
              <SelectItem value="webhook">A service: a vendor or your own</SelectItem>
            </SelectContent>
          </Select>
        </Field>
      </div>

      <fieldset className="grid gap-3">
        <legend className="mb-2 text-sm font-medium">When it looks</legend>
        {PHASES.map((p) => (
          <Check
            key={p}
            id={`g-phase-${p}`}
            checked={f.phases.includes(p)}
            onChange={(on) => set("phases", on ? PHASES.filter((x) => x === p || f.phases.includes(x)) : f.phases.filter((x) => x !== p))}
            hint={PHASE_HINT[p]}
          >
            {PHASE_LABEL[p]}
          </Check>
        ))}
        {errors.phases && (
          <p role="alert" className="text-xs text-destructive">
            {errors.phases}
          </p>
        )}
        {f.phases.includes("post_call") && (
          <Field id="g-stream" label="Streamed answers" hint={f.stream_mode === "hold" ? "Each window is held until it has been allowed: nothing unchecked reaches the caller." : "Text goes out as it comes, and the stream ends where a window is blocked."}>
            <Select value={f.stream_mode} onValueChange={(v) => set("stream_mode", v as Form["stream_mode"])}>
              <SelectTrigger id="g-stream" className="w-72" aria-describedby="g-stream-hint">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="cut_off">Let text through, cut off on a block</SelectItem>
                <SelectItem value="hold">Hold each window until checked</SelectItem>
              </SelectContent>
            </Select>
          </Field>
        )}
      </fieldset>

      {forTeam ? (
        <p className="text-sm text-muted-foreground">Once approved it is attached to your team, and applies to its requests.</p>
      ) : (
      <fieldset className="grid gap-3">
        <legend className="mb-2 text-sm font-medium">Where it applies by itself</legend>
        <Check id="g-default" checked={f.default_on} onChange={(v) => set("default_on", v)} hint="Otherwise only where it is attached, through a policy, or when a request asks for it.">
          Every request
        </Check>
        {!f.default_on && (
          <Field id="g-models" label="Requests for these models" hint="Optional. Model groups; a name may end in *.">
            <ListInput id="g-models" value={f.models} onChange={(v) => set("models", v)} suggestions={modelNames} describedBy="g-models-hint" />
          </Field>
        )}
        <Check id="g-enabled" checked={f.enabled} onChange={(v) => set("enabled", v)} hint="A guardrail turned off applies nowhere, and stays attached for when it is on again.">
          On
        </Check>
      </fieldset>
      )}

      {f.kind === "builtin" ? (
        <fieldset className="grid gap-4">
          <legend className="mb-2 text-sm font-medium">What it checks</legend>
          {errors.pii && (
            <p role="alert" className="text-xs text-destructive">
              {errors.pii}
            </p>
          )}
          <div className="grid gap-3 rounded-lg border p-4">
            <Check id="g-pii" checked={f.pii} onChange={(v) => set("pii", v)} hint="Found by pattern and checksum, without a network call.">
              Personal data
            </Check>
            {f.pii && (
              <div className="grid gap-3 pl-6">
                <div className="grid gap-2 sm:grid-cols-2">
                  {PII_ENTITIES.map((e) => (
                    <Check key={e} id={`g-pii-${e}`} checked={f.pii_entities.includes(e)} onChange={(on) => set("pii_entities", on ? [...f.pii_entities, e] : f.pii_entities.filter((x) => x !== e))}>
                      {PII_LABEL[e]}
                    </Check>
                  ))}
                </div>
                {errors.pii_entities && (
                  <p role="alert" className="text-xs text-destructive">
                    {errors.pii_entities}
                  </p>
                )}
                <Field id="g-pii-action" label="When found">
                  <ActionSelect id="g-pii-action" value={f.pii_action} onChange={(v) => set("pii_action", v)} />
                </Field>
              </div>
            )}
          </div>
          <div className="grid gap-3 rounded-lg border p-4">
            <Check id="g-secrets" checked={f.secrets} onChange={(v) => set("secrets", v)} hint="Cloud and API keys, private keys and tokens.">
              Secrets
            </Check>
            {f.secrets && (
              <div className="pl-6">
                <Field id="g-secrets-action" label="When found">
                  <ActionSelect id="g-secrets-action" value={f.secrets_action} onChange={(v) => set("secrets_action", v)} />
                </Field>
              </div>
            )}
          </div>
          <div className="grid gap-3 rounded-lg border p-4">
            <Check id="g-keywords" checked={f.keywords} onChange={(v) => set("keywords", v)} hint="Words or phrases of your own, matched as whole words.">
              Words
            </Check>
            {f.keywords && (
              <div className="grid gap-3 pl-6">
                <Field id="g-words" label="Words or phrases" error={errors.keyword_words}>
                  <ListInput id="g-words" value={f.keyword_words} onChange={(v) => set("keyword_words", v)} invalid={!!errors.keyword_words} describedBy={errors.keyword_words ? "g-words-error" : undefined} />
                </Field>
                <Check id="g-case" checked={f.keyword_case_sensitive} onChange={(v) => set("keyword_case_sensitive", v)}>
                  Match case
                </Check>
                <Field id="g-words-action" label="When found">
                  <ActionSelect id="g-words-action" value={f.keyword_action} onChange={(v) => set("keyword_action", v)} />
                </Field>
              </div>
            )}
          </div>
          <div className="grid gap-3 rounded-lg border p-4">
            <Check id="g-tools" checked={f.tools} onChange={(v) => set("tools", v)} hint="Which tools a request may declare and an answer may call. A request breaking the rule is blocked.">
              Tools
            </Check>
            {f.tools && (
              <div className="grid gap-3 pl-6 sm:grid-cols-2">
                <Field id="g-allow" label="Only these" hint="Empty allows any not denied." error={errors.tools_allow}>
                  <ListInput id="g-allow" value={f.tools_allow} onChange={(v) => set("tools_allow", v)} invalid={!!errors.tools_allow} describedBy="g-allow-hint" />
                </Field>
                <Field id="g-deny" label="Never these">
                  <ListInput id="g-deny" value={f.tools_deny} onChange={(v) => set("tools_deny", v)} />
                </Field>
              </div>
            )}
          </div>
        </fieldset>
      ) : (
        <fieldset className="grid gap-4">
          <legend className="mb-2 text-sm font-medium">The service</legend>
          <p className="text-sm text-muted-foreground">
            It is sent the text of each request (or answer) and answers allow, block or mask, as the guardrail webhook contract says.
            {editing && " Its address's path, header values and signing secret are never shown: type them again to save."}
          </p>
          <Field id="g-url" label="Address" error={errors.url}>
            <Input {...described("g-url", errors.url)} value={f.url} onChange={(e) => set("url", e.target.value)} placeholder="https://guard.example.com/check" autoComplete="off" />
          </Field>
          <div className="grid gap-2">
            <Label>Headers sent with each check</Label>
            {f.headers.map((h, i) => (
              <div key={i} className="flex gap-2">
                <Input aria-label={`Header ${i + 1} name`} value={h.name} onChange={(e) => set("headers", f.headers.map((x, j) => (j === i ? { ...x, name: e.target.value } : x)))} placeholder="authorization" />
                <Input aria-label={`Header ${i + 1} value`} type="password" value={h.value} onChange={(e) => set("headers", f.headers.map((x, j) => (j === i ? { ...x, value: e.target.value } : x)))} placeholder="Its value" autoComplete="new-password" />
                <Button type="button" variant="ghost" size="icon" aria-label={`Remove header ${i + 1}`} onClick={() => set("headers", f.headers.filter((_, j) => j !== i))}>
                  <Trash2Icon />
                </Button>
              </div>
            ))}
            {errors.headers && (
              <p role="alert" className="text-xs text-destructive">
                {errors.headers}
              </p>
            )}
            <Button type="button" variant="outline" size="sm" className="w-fit" onClick={() => set("headers", [...f.headers, { name: "", value: "" }])}>
              <PlusIcon /> Add a header
            </Button>
          </div>
          <Check id="g-sign" checked={f.sign} onChange={(v) => set("sign", v)} hint="Each check carries x-llmvega-signature, so the service can tell it came from here.">
            Sign each check
          </Check>
          {f.sign && (
            <Field id="g-secret" label="Signing secret" hint="At least 16 characters." error={errors.signing_secret}>
              <Input {...described("g-secret", errors.signing_secret, true)} type="password" value={f.signing_secret} onChange={(e) => set("signing_secret", e.target.value)} autoComplete="new-password" />
            </Field>
          )}
          <div className="grid gap-4 sm:grid-cols-3">
            <Field id="g-timeout" label="Time limit (ms)" error={errors.timeout_ms}>
              <Input {...described("g-timeout", errors.timeout_ms)} inputMode="numeric" value={f.timeout_ms} onChange={(e) => set("timeout_ms", e.target.value)} />
            </Field>
            <Field id="g-onerror" label="When it fails or is too slow">
              <Select value={f.on_error} onValueChange={(v) => set("on_error", v as Form["on_error"])}>
                <SelectTrigger id="g-onerror">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="allow">Let the request through</SelectItem>
                  <SelectItem value="block">Block the request</SelectItem>
                </SelectContent>
              </Select>
            </Field>
            <Field id="g-ttl" label="Keep verdicts (seconds)" hint="The same text from the same caller is checked once." error={errors.cache_ttl_secs}>
              <Input {...described("g-ttl", errors.cache_ttl_secs, true)} inputMode="numeric" value={f.cache_ttl_secs} onChange={(e) => set("cache_ttl_secs", e.target.value)} />
            </Field>
          </div>
        </fieldset>
      )}

      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />} {submitLabel}
        </Button>
      </div>
    </form>
  );
}
