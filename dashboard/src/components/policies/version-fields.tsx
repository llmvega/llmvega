"use client";

import { useQuery } from "@tanstack/react-query";
import { Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { Checkbox } from "@/components/ui/checkbox";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import type { Guardrail } from "@/lib/guardrails";
import { CALL_TYPE_LABEL, type PolicyVersion } from "@/lib/policies";

/** What a version holds, as a form edits it. */
export interface VersionDraft {
  guardrails: string[];
  exempt: string[];
  models: string[];
  tags: string[];
  call_types: string[];
  note: string;
}

export function draftOf(v?: Pick<PolicyVersion, "guardrails" | "exempt" | "conditions"> | null): VersionDraft {
  return {
    guardrails: v?.guardrails ?? [],
    exempt: v?.exempt ?? [],
    models: v?.conditions?.models ?? [],
    tags: v?.conditions?.tags ?? [],
    call_types: v?.conditions?.call_types ?? [],
    note: "",
  };
}

export function bodyOfDraft(d: VersionDraft) {
  return {
    guardrails: d.guardrails,
    exempt: d.exempt,
    conditions: { models: d.models, tags: d.tags, call_types: d.call_types },
    ...(d.note.trim() ? { note: d.note.trim() } : {}),
  };
}

/** The guardrails there are, by name, for suggestions. */
export function useGuardrailNames() {
  const { can } = useSession();
  const q = useQuery({
    queryKey: ["guardrails"],
    queryFn: async () => (await data(api.GET("/admin/v1/guardrails"))) as unknown as { data: Guardrail[] },
    enabled: can("guardrails:read"),
  });
  return (q.data?.data ?? []).map((g) => g.name).sort();
}

/**
 * The guardrails a version adds, those it leaves out of what it inherits, and when it applies.
 * `inherited` is what the parent policy comes to; without a parent there is nothing to exempt.
 */
export function VersionFields({ draft, onChange, inherited, error }: { draft: VersionDraft; onChange: (d: VersionDraft) => void; inherited?: string[] | null; error?: string }) {
  const { can } = useSession();
  const guardrails = useGuardrailNames();
  const models = useQuery({ queryKey: ["models"], queryFn: () => data(api.GET("/admin/v1/models")), enabled: can("models:read"), retry: false });
  const modelNames = [...new Set((models.data?.data ?? []).map((m) => m.model_group))].sort();
  const set = <K extends keyof VersionDraft>(k: K, v: VersionDraft[K]) => onChange({ ...draft, [k]: v });

  return (
    <div className="grid gap-4">
      <Field id="v-guardrails" label="Guardrails" hint={inherited ? "Besides those it inherits." : "By name."} error={error}>
        <ListInput
          id="v-guardrails"
          value={draft.guardrails}
          onChange={(v) => set("guardrails", v)}
          suggestions={guardrails}
          validate={(n) => (guardrails.length && !guardrails.includes(n) ? `There is no guardrail named ${n}.` : undefined)}
          describedBy="v-guardrails-hint"
        />
      </Field>
      {inherited && (
        <Field id="v-exempt" label="Leave out of what it inherits" hint={inherited.length ? `It inherits ${inherited.join(", ")}.` : "Its parent applies no guardrails yet."}>
          <ListInput
            id="v-exempt"
            value={draft.exempt}
            onChange={(v) => set("exempt", v)}
            suggestions={inherited}
            validate={(n) => (!inherited.includes(n) ? `${n} is not inherited.` : undefined)}
            describedBy="v-exempt-hint"
          />
        </Field>
      )}
      <fieldset className="grid gap-3 rounded-lg border p-4">
        <legend className="px-1 text-sm font-medium">Only for requests</legend>
        <p className="text-xs text-muted-foreground">Each list that is not empty must match; all empty, it applies to every request where it is attached.</p>
        <Field id="v-models" label="For these models" hint="Model groups; a name may end in *.">
          <ListInput id="v-models" value={draft.models} onChange={(v) => set("models", v)} suggestions={modelNames} describedBy="v-models-hint" />
        </Field>
        <Field id="v-tags" label="Carrying any of these tags">
          <ListInput id="v-tags" value={draft.tags} onChange={(v) => set("tags", v)} />
        </Field>
        <div className="grid gap-2">
          <Label>Of these kinds</Label>
          <div className="grid gap-2 sm:grid-cols-2">
            {Object.entries(CALL_TYPE_LABEL).map(([value, label]) => (
              <div key={value} className="flex items-center gap-2">
                <Checkbox
                  id={`v-call-${value}`}
                  checked={draft.call_types.includes(value)}
                  onCheckedChange={(on) => set("call_types", on === true ? [...draft.call_types, value] : draft.call_types.filter((x) => x !== value))}
                />
                <Label htmlFor={`v-call-${value}`} className="font-normal">
                  {label}
                </Label>
              </div>
            ))}
          </div>
        </div>
      </fieldset>
      <Field id="v-note" label="What changed, and why" hint="Optional. Kept with the version.">
        <Textarea id="v-note" aria-describedby="v-note-hint" rows={2} value={draft.note} onChange={(e) => set("note", e.target.value)} maxLength={1000} />
      </Field>
    </div>
  );
}
