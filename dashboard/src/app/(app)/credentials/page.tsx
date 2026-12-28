"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { KeyRoundIcon, LoaderCircleIcon, PencilIcon, PlusIcon, Trash2Icon } from "lucide-react";
import { useState } from "react";
import { Controller, useFieldArray, useForm } from "react-hook-form";
import { toast } from "sonner";
import { z } from "zod";
import { useConfirm } from "@/components/confirm";
import { described, Field } from "@/components/forms/field";
import { CREDENTIAL_NAMES } from "@/components/models/model-form";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { dateTime } from "@/lib/format";

type Credential = Schemas["CredentialView"];

const schema = z.object({
  name: z
    .string()
    .trim()
    .min(1, "Name it.")
    .max(100)
    .regex(/^[A-Za-z0-9._-]+$/, "Letters, digits, `-`, `_` and `.` only."),
  description: z.string().max(500, "At most 500 characters."),
  provider: z.string(),
  replace: z.boolean(),
  api_key: z.string(),
  values: z.array(z.object({ name: z.string().min(1, "Choose a name."), value: z.string().min(1, "Give a value.") })),
});
type Values = z.infer<typeof schema>;

function CredentialForm({ current, onDone }: { current?: Credential; onDone: () => void }) {
  const providers = useQuery({ queryKey: ["providers"], queryFn: () => data(api.GET("/admin/v1/providers")) });
  const form = useForm<Values>({
    resolver: zodResolver(
      schema.refine((v) => !v.replace || v.api_key !== "" || v.values.length > 0, { path: ["api_key"], message: "Give an API key or at least one value." }),
    ),
    defaultValues: {
      name: current?.name ?? "",
      description: current?.description ?? "",
      provider: current?.provider ?? "",
      replace: !current,
      api_key: "",
      values: [],
    },
  });
  const { errors, isSubmitting } = form.formState;
  const values = useFieldArray({ control: form.control, name: "values" });
  const replace = form.watch("replace");

  async function submit(v: Values) {
    const secrets = v.replace
      ? { api_key: v.api_key || null, credentials: Object.fromEntries(v.values.map((x) => [x.name, x.value])) }
      : {};
    try {
      if (current) {
        await data(
          api.PATCH("/admin/v1/credentials/{id}", {
            params: { path: { id: current.id } },
            body: {
              ...(v.name !== current.name ? { name: v.name } : {}),
              ...(v.description !== (current.description ?? "") ? { description: v.description || null } : {}),
              ...(v.provider !== (current.provider ?? "") ? { provider: v.provider || null } : {}),
              ...secrets,
            },
          }),
        );
      } else {
        await data(api.POST("/admin/v1/credentials", { body: { name: v.name, description: v.description || null, provider: v.provider || null, ...secrets } }));
      }
      toast.success(current ? "Saved" : `Added ${v.name}`);
      onDone();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not save.");
    }
  }

  return (
    <form className="grid gap-4" onSubmit={form.handleSubmit(submit)} noValidate>
      <div className="grid gap-4 sm:grid-cols-2">
        <Field id="c-name" label="Name" hint="How models refer to it." error={errors.name?.message}>
          <Input placeholder="openai-prod" {...described("c-name", errors.name?.message, true)} {...form.register("name")} />
        </Field>
        <Field id="c-provider" label="For provider" hint="Only its models may use it. Optional.">
          <Controller
            control={form.control}
            name="provider"
            render={({ field }) => (
              <Select value={field.value || "any"} onValueChange={(v) => field.onChange(v === "any" ? "" : v)}>
                <SelectTrigger id="c-provider" aria-describedby="c-provider-hint">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="any">Any provider</SelectItem>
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
      </div>
      <Field id="c-description" label="Description" hint="Optional." error={errors.description?.message}>
        <Textarea rows={2} {...described("c-description", errors.description?.message, true)} {...form.register("description")} />
      </Field>

      {current && (
        <label className="flex items-center gap-2 text-sm">
          <input type="checkbox" className="accent-primary" {...form.register("replace")} /> Replace its values
          <span className="text-muted-foreground">(every model using it changes at once)</span>
        </label>
      )}
      {replace && (
        <fieldset className="grid gap-3 rounded-lg border p-4">
          <legend className="px-1 text-sm font-medium">Values</legend>
          <Field id="c-key" label="API key" error={errors.api_key?.message}>
            <Input type="password" autoComplete="off" {...described("c-key", errors.api_key?.message)} {...form.register("api_key")} />
          </Field>
          {values.fields.map((f, i) => (
            <div key={f.id} className="flex items-end gap-2">
              <Field id={`c-v-name-${i}`} label="Name" error={errors.values?.[i]?.name?.message}>
                <Controller
                  control={form.control}
                  name={`values.${i}.name`}
                  render={({ field }) => (
                    <Select value={field.value} onValueChange={field.onChange}>
                      <SelectTrigger id={`c-v-name-${i}`} className="w-56">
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
                <Field id={`c-v-value-${i}`} label="Value" error={errors.values?.[i]?.value?.message}>
                  <Input type="password" autoComplete="off" id={`c-v-value-${i}`} {...form.register(`values.${i}.value`)} />
                </Field>
              </div>
              <Button type="button" variant="ghost" size="icon" aria-label="Remove this value" onClick={() => values.remove(i)}>
                <Trash2Icon />
              </Button>
            </div>
          ))}
          <Button type="button" variant="outline" size="sm" className="w-fit" onClick={() => values.append({ name: "", value: "" })}>
            <PlusIcon /> Add a value
          </Button>
          <p className="text-xs text-muted-foreground">Values only: never names of files, profiles or roles for the gateway to read. They are encrypted, and never shown again.</p>
        </fieldset>
      )}
      <div className="flex justify-end">
        <Button type="submit" disabled={isSubmitting}>
          {isSubmitting && <LoaderCircleIcon className="animate-spin" />} {current ? "Save" : "Add the credential"}
        </Button>
      </div>
    </form>
  );
}

export default function CredentialsPage() {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [editing, setEditing] = useState<Credential | "new" | null>(null);
  const list = useQuery({
    queryKey: ["credentials", "all"],
    queryFn: () => data(api.GET("/admin/v1/credentials", { params: { query: { limit: "200" } } })),
  });
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["credentials"] });
  const write = can("models:write");

  return (
    <>
      <PageHeader
        title="Credentials"
        description="Provider credentials with a name, which models added here can share. Change one, and every model using it follows."
        actions={
          write && (
            <Button onClick={() => setEditing("new")}>
              <PlusIcon /> Add a credential
            </Button>
          )
        }
      />
      {list.error ? (
        <ErrorState error={list.error} retry={() => list.refetch()} />
      ) : list.isPending ? (
        <Skeleton className="h-48" />
      ) : list.data.data.length === 0 ? (
        <EmptyState title="No credentials yet" action={write && <Button onClick={() => setEditing("new")}><PlusIcon /> Add a credential</Button>}>
          Save a provider key once, then choose it for each model that uses it.
        </EmptyState>
      ) : (
        <div className="rounded-lg border">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>Provider</TableHead>
                <TableHead>Holds</TableHead>
                <TableHead className="text-right">Models</TableHead>
                <TableHead>Changed</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {list.data.data.map((c) => (
                <TableRow key={c.id}>
                  <TableCell>
                    <div className="flex items-center gap-2 font-medium">
                      <KeyRoundIcon className="size-4 text-muted-foreground" aria-hidden /> {c.name}
                    </div>
                    {c.description && <p className="max-w-80 truncate text-xs text-muted-foreground">{c.description}</p>}
                  </TableCell>
                  <TableCell>{c.provider ?? <span className="text-muted-foreground">Any</span>}</TableCell>
                  <TableCell>
                    <div className="flex flex-wrap gap-1">
                      {c.has_api_key && <Badge variant="secondary">API key</Badge>}
                      {c.credential_names.map((n) => (
                        <Badge key={n} variant="outline" className="font-mono">
                          {n}
                        </Badge>
                      ))}
                    </div>
                  </TableCell>
                  <TableCell className="text-right tabular-nums">{c.models}</TableCell>
                  <TableCell className="text-muted-foreground">{dateTime(c.updated_at)}</TableCell>
                  <TableCell className="text-right whitespace-nowrap">
                    {write && (
                      <>
                        <Button variant="ghost" size="icon" aria-label={`Edit ${c.name}`} onClick={() => setEditing(c)}>
                          <PencilIcon />
                        </Button>
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Delete ${c.name}`}
                          disabled={c.models > 0}
                          title={c.models > 0 ? "Models use it: change them first" : undefined}
                          onClick={() =>
                            confirm({
                              title: `Delete ${c.name}?`,
                              body: "Its values are gone for good.",
                              confirm: "Delete",
                              destructive: true,
                              done: "Deleted",
                              action: async () => {
                                await data(api.DELETE("/admin/v1/credentials/{id}", { params: { path: { id: c.id } } }));
                                refresh();
                              },
                            })
                          }
                        >
                          <Trash2Icon />
                        </Button>
                      </>
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}
      <Dialog open={editing !== null} onOpenChange={(open) => !open && setEditing(null)}>
        {editing && (
          <DialogContent className="sm:max-w-2xl">
            <DialogHeader>
              <DialogTitle>{editing === "new" ? "Add a credential" : `Edit ${editing.name}`}</DialogTitle>
              <DialogDescription>{editing === "new" ? "Its values are encrypted, and never shown again." : "Its values stay unless replaced."}</DialogDescription>
            </DialogHeader>
            <CredentialForm
              current={editing === "new" ? undefined : editing}
              onDone={() => {
                setEditing(null);
                refresh();
              }}
            />
          </DialogContent>
        )}
      </Dialog>
      {dialog}
    </>
  );
}
