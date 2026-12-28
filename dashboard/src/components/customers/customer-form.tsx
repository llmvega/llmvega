"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { LoaderCircleIcon } from "lucide-react";
import { Controller, useForm } from "react-hook-form";
import { toast } from "sonner";
import { z } from "zod";
import { described, Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { api, data, type Schemas } from "@/lib/api/client";
import { type Scope } from "@/lib/api/session";

type Customer = Schemas["Customer"];
type Organization = Schemas["Organization"];

/** A region as providers name them (`eu-west-1`, `europe-west4`), or a prefix ending in `*`. */
export const REGION = /^[a-z0-9][a-z0-9-]*\*?$|^\*$/;

const schema = z.object({
  external_id: z.string().trim().min(1, "The ID your callers send for this customer.").max(256, "At most 256 characters."),
  name: z.string().trim().max(200, "At most 200 characters."),
  organization_id: z.string(),
  models: z.array(z.string()),
  allowed_regions: z.array(z.string()),
});
type Values = z.infer<typeof schema>;

export const scopeOf = (org?: string | null): Scope => (org ? { type: "organization", id: org } : { type: "instance" });

export function CustomerForm({ orgs, current, defaultOrg, onDone }: { orgs: Organization[]; current?: Customer; defaultOrg: string; onDone: () => void }) {
  const form = useForm<Values>({
    resolver: zodResolver(schema),
    defaultValues: {
      external_id: current?.external_id ?? "",
      name: current?.name ?? "",
      organization_id: current?.organization_id ?? defaultOrg,
      models: current?.models ?? [],
      allowed_regions: current?.allowed_regions ?? [],
    },
  });
  const { errors, isSubmitting } = form.formState;
  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={form.handleSubmit(async (v) => {
        try {
          if (current) {
            await data(
              api.PATCH("/admin/v1/customers/{id}", {
                params: { path: { id: current.id } },
                body: {
                  ...(v.name !== (current.name ?? "") ? { name: v.name || null } : {}),
                  ...(JSON.stringify(v.models) !== JSON.stringify(current.models) ? { models: v.models } : {}),
                  ...(JSON.stringify(v.allowed_regions) !== JSON.stringify(current.allowed_regions) ? { allowed_regions: v.allowed_regions } : {}),
                },
              }),
            );
            toast.success("Saved");
          } else {
            await data(
              api.POST("/admin/v1/customers", {
                body: {
                  external_id: v.external_id,
                  name: v.name || null,
                  organization_id: v.organization_id || null,
                  models: v.models,
                  allowed_regions: v.allowed_regions,
                },
              }),
            );
            toast.success(`Added ${v.name || v.external_id}`);
          }
          onDone();
        } catch (e) {
          toast.error(e instanceof Error ? e.message : "Could not save the customer.");
        }
      })}
    >
      <div className="grid gap-4 sm:grid-cols-2">
        <Field id="c-external" label="Customer ID" hint={current ? "It cannot change." : "What callers send as `user`, or in the x-llmvega-end-user-id header, with this organization's keys."} error={errors.external_id?.message}>
          <Input disabled={!!current} className="font-mono" autoFocus={!current} {...described("c-external", errors.external_id?.message, true)} {...form.register("external_id")} />
        </Field>
        <Field id="c-name" label="Name" hint="Optional, for people." error={errors.name?.message}>
          <Input {...described("c-name", errors.name?.message, true)} {...form.register("name")} />
        </Field>
      </div>
      {!current && orgs.length > 0 && (
        <Field id="c-org" label="Organization" hint="Its models are then the most this customer may use.">
          <Controller
            control={form.control}
            name="organization_id"
            render={({ field }) => (
              <Select value={field.value || "none"} onValueChange={(v) => field.onChange(v === "none" ? "" : v)}>
                <SelectTrigger id="c-org" aria-describedby="c-org-hint">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="none">None</SelectItem>
                  {orgs.map((o) => (
                    <SelectItem key={o.id} value={o.id}>
                      {o.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            )}
          />
        </Field>
      )}
      <Field id="c-models" label="Models" hint="Empty: every model its organization allows.">
        <Controller control={form.control} name="models" render={({ field }) => <ListInput id="c-models" value={field.value} onChange={field.onChange} describedBy="c-models-hint" />} />
      </Field>
      <Field id="c-regions" label="Regions" hint="Where its requests may be served, such as eu-west-1 or eu-*. Empty: anywhere.">
        <Controller
          control={form.control}
          name="allowed_regions"
          render={({ field }) => (
            <ListInput
              id="c-regions"
              value={field.value}
              onChange={field.onChange}
              describedBy="c-regions-hint"
              validate={(r) => (REGION.test(r) ? undefined : "Lower-case letters, digits and `-`, optionally ending in `*`.")}
            />
          )}
        />
      </Field>
      <div className="flex justify-end">
        <Button type="submit" disabled={isSubmitting}>
          {isSubmitting && <LoaderCircleIcon className="animate-spin" />} {current ? "Save" : "Add the customer"}
        </Button>
      </div>
    </form>
  );
}
