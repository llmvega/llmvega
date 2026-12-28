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
import { Textarea } from "@/components/ui/textarea";
import { api, data, type Schemas } from "@/lib/api/client";

type Project = Schemas["Project"];
type Team = Schemas["Team"];

const schema = z.object({
  team_id: z.string().min(1, "Choose its team."),
  name: z.string().trim().min(1, "Name the project.").max(200, "At most 200 characters."),
  description: z.string().max(1000, "At most 1000 characters."),
  models: z.array(z.string()),
});
type Values = z.infer<typeof schema>;

export function ProjectForm({ teams, current, onDone }: { teams: Team[]; current?: Project; onDone: () => void }) {
  const form = useForm<Values>({
    resolver: zodResolver(schema),
    defaultValues: { team_id: current?.team_id ?? "", name: current?.name ?? "", description: current?.description ?? "", models: current?.models ?? [] },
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
              api.PATCH("/admin/v1/projects/{id}", {
                params: { path: { id: current.id } },
                body: {
                  ...(v.name !== current.name ? { name: v.name } : {}),
                  ...(v.description !== (current.description ?? "") ? { description: v.description || null } : {}),
                  ...(JSON.stringify(v.models) !== JSON.stringify(current.models) ? { models: v.models } : {}),
                },
              }),
            );
            toast.success("Saved");
          } else {
            const made = await data(api.POST("/admin/v1/projects", { body: { team_id: v.team_id, name: v.name, description: v.description || null, models: v.models } }));
            toast.success(`Created ${made.name}`);
          }
          onDone();
        } catch (e) {
          toast.error(e instanceof Error ? e.message : "Could not save the project.");
        }
      })}
    >
      {!current && (
        <Field id="p-team" label="Team" hint="Its spend and limits count toward this team." error={errors.team_id?.message}>
          <Controller
            control={form.control}
            name="team_id"
            render={({ field }) => (
              <Select value={field.value} onValueChange={field.onChange}>
                <SelectTrigger id="p-team" aria-invalid={errors.team_id ? true : undefined}>
                  <SelectValue placeholder="Choose a team" />
                </SelectTrigger>
                <SelectContent>
                  {teams.map((t) => (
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
      <Field id="p-name" label="Name" error={errors.name?.message}>
        <Input autoFocus {...described("p-name", errors.name?.message)} {...form.register("name")} />
      </Field>
      <Field id="p-description" label="Description" hint="Optional." error={errors.description?.message}>
        <Textarea rows={2} {...described("p-description", errors.description?.message, true)} {...form.register("description")} />
      </Field>
      <Field id="p-models" label="Models" hint="Within its team's. Empty: every model its team allows.">
        <Controller control={form.control} name="models" render={({ field }) => <ListInput id="p-models" value={field.value} onChange={field.onChange} describedBy="p-models-hint" />} />
      </Field>
      <div className="flex justify-end">
        <Button type="submit" disabled={isSubmitting}>
          {isSubmitting && <LoaderCircleIcon className="animate-spin" />} {current ? "Save" : "Create the project"}
        </Button>
      </div>
    </form>
  );
}
