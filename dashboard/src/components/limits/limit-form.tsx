"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { LoaderCircleIcon } from "lucide-react";
import { useState } from "react";
import { Controller, useForm } from "react-hook-form";
import { toast } from "sonner";
import { z } from "zod";
import { EntityPicker, type Entity } from "@/components/entity-picker";
import { described, Field } from "@/components/forms/field";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { api, data, type Schemas } from "@/lib/api/client";

type RateLimit = Schemas["RateLimit"];

const whole = z.string().trim().refine((v) => v === "" || (/^\d+$/.test(v) && Number(v) > 0), { message: "A whole number above 0." });

const schema = z
  .object({
    model: z.string().trim(),
    rpm: whole,
    tpm: whole,
    tpd: whole,
    max_parallel: whole,
    max_session_requests: whole,
    limit_type: z.enum(["guaranteed", "best_effort", "dynamic"]),
    priority_weight: whole,
  })
  .refine((v) => v.limit_type === "dynamic" || [v.rpm, v.tpm, v.tpd, v.max_parallel, v.max_session_requests].some((x) => x !== ""), {
    path: ["rpm"],
    message: "Set at least one limit.",
  });
type Values = z.infer<typeof schema>;

const TYPES = [
  { value: "guaranteed", label: "Firm", hint: "Refuses at the limit." },
  { value: "best_effort", label: "Soft", hint: "Goes past the limit while the model has room." },
  { value: "dynamic", label: "Shared", hint: "When the model is busy, shares it by weight among those using it." },
] as const;

const str = (n?: number | null) => (n == null ? "" : String(n));
const numOrNull = (s: string) => (s === "" ? null : Number(s));

/** Sets a rate limit on something, or replaces an existing limit's values. */
export function LimitForm({ current, entity: fixed, onDone }: { current?: RateLimit; entity?: Entity; onDone: () => void }) {
  const [entity, setEntity] = useState<Entity | null>(fixed ?? null);
  const form = useForm<Values>({
    resolver: zodResolver(schema),
    defaultValues: {
      model: current?.model ?? "",
      rpm: str(current?.rpm),
      tpm: str(current?.tpm),
      tpd: str(current?.tpd),
      max_parallel: str(current?.max_parallel),
      max_session_requests: str(current?.max_session_requests),
      limit_type: (current?.limit_type as Values["limit_type"]) ?? "guaranteed",
      priority_weight: str(current?.priority_weight ?? 1),
    },
  });
  const { errors, isSubmitting } = form.formState;
  const type = form.watch("limit_type");

  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={form.handleSubmit(async (v) => {
        const values = {
          rpm: numOrNull(v.rpm),
          tpm: numOrNull(v.tpm),
          tpd: numOrNull(v.tpd),
          max_parallel: numOrNull(v.max_parallel),
          max_session_requests: numOrNull(v.max_session_requests),
          limit_type: v.limit_type,
          priority_weight: v.limit_type === "dynamic" ? numOrNull(v.priority_weight) : null,
        };
        try {
          if (current) {
            await data(api.PATCH("/admin/v1/rate_limits/{id}", { params: { path: { id: current.id } }, body: values }));
            toast.success("Saved");
          } else {
            if (!entity) return toast.error("Choose what it limits.");
            await data(api.POST("/admin/v1/rate_limits", { body: { ...entity, model: v.model || null, ...values } }));
            toast.success("Limit set");
          }
          onDone();
        } catch (e) {
          toast.error(e instanceof Error ? e.message : "Could not save the limit.");
        }
      })}
    >
      {!current && !fixed && <EntityPicker value={entity} onChange={setEntity} />}
      {!current && (
        <Field id="l-model" label="Only for the model" hint="Optional: a model name, or a pattern ending in `*`. Empty: every model.">
          <Input {...described("l-model", undefined, true)} {...form.register("model")} />
        </Field>
      )}
      <div className="grid gap-4 sm:grid-cols-3">
        <Field id="l-rpm" label="Requests a minute" error={errors.rpm?.message}>
          <Input inputMode="numeric" {...described("l-rpm", errors.rpm?.message)} {...form.register("rpm")} />
        </Field>
        <Field id="l-tpm" label="Tokens a minute" error={errors.tpm?.message}>
          <Input inputMode="numeric" {...described("l-tpm", errors.tpm?.message)} {...form.register("tpm")} />
        </Field>
        <Field id="l-tpd" label="Tokens a day" error={errors.tpd?.message}>
          <Input inputMode="numeric" {...described("l-tpd", errors.tpd?.message)} {...form.register("tpd")} />
        </Field>
        <Field id="l-parallel" label="At once" error={errors.max_parallel?.message}>
          <Input inputMode="numeric" {...described("l-parallel", errors.max_parallel?.message)} {...form.register("max_parallel")} />
        </Field>
        <Field id="l-session" label="Requests a session" hint="Stops an agent going round in circles." error={errors.max_session_requests?.message}>
          <Input inputMode="numeric" {...described("l-session", errors.max_session_requests?.message, true)} {...form.register("max_session_requests")} />
        </Field>
      </div>
      <div className="grid gap-4 sm:grid-cols-2">
        <Field id="l-type" label="Kind" hint={TYPES.find((t) => t.value === type)?.hint}>
          <Controller
            control={form.control}
            name="limit_type"
            render={({ field }) => (
              <Select value={field.value} onValueChange={field.onChange}>
                <SelectTrigger id="l-type" aria-describedby="l-type-hint">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {TYPES.map((t) => (
                    <SelectItem key={t.value} value={t.value}>
                      {t.label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            )}
          />
        </Field>
        {type === "dynamic" && (
          <Field id="l-weight" label="Weight" hint="A share of a busy model, against others' weights." error={errors.priority_weight?.message}>
            <Input inputMode="numeric" {...described("l-weight", errors.priority_weight?.message, true)} {...form.register("priority_weight")} />
          </Field>
        )}
      </div>
      {current && <p className="text-xs text-muted-foreground">Saving replaces all its values: an empty field stops limiting that.</p>}
      <div className="flex justify-end">
        <Button type="submit" disabled={isSubmitting || (!current && !entity)}>
          {isSubmitting && <LoaderCircleIcon className="animate-spin" />} {current ? "Save" : "Set the limit"}
        </Button>
      </div>
    </form>
  );
}

/** A limit's values in words, such as "60 requests a minute · 3 at once". */
export function describeLimit(l: Pick<RateLimit, "rpm" | "tpm" | "tpd" | "max_parallel" | "max_session_requests">): string {
  const parts = [
    l.rpm != null && `${l.rpm.toLocaleString()} requests a minute`,
    l.tpm != null && `${l.tpm.toLocaleString()} tokens a minute`,
    l.tpd != null && `${l.tpd.toLocaleString()} tokens a day`,
    l.max_parallel != null && `${l.max_parallel} at once`,
    l.max_session_requests != null && `${l.max_session_requests.toLocaleString()} requests a session`,
  ].filter(Boolean);
  return parts.length ? parts.join(" · ") : "A share of a busy model";
}
