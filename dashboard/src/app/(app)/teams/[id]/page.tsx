"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowLeftIcon, BanIcon, CircleCheckIcon, LoaderCircleIcon, PlusIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useParams, useRouter } from "next/navigation";
import { useState } from "react";
import { Controller, useForm } from "react-hook-form";
import { toast } from "sonner";
import { z } from "zod";
import { useConfirm } from "@/components/confirm";
import { Members } from "@/components/members";
import { described, Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { storeBodiesOf, StoreBodiesSelect } from "@/components/forms/store-bodies";
import { KeysCard } from "@/components/keys/keys-card";
import { EntityGuardrails } from "@/components/guardrails/entity-guardrails";
import { EntityLimits } from "@/components/limits/entity-limits";
import { RelatedLinks } from "@/components/related-links";
import { ErrorState } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { ApiError, api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { useOrganizations } from "@/lib/organizations";

type Team = Schemas["Team"];

// -------------------------------------------------------------------------------------------------
// Settings
// -------------------------------------------------------------------------------------------------

const settingsSchema = z.object({
  name: z.string().trim().min(1, "Name the team.").max(200),
  models: z.array(z.string()),
  self_join: z.boolean(),
  store_bodies: z.enum(["default", "on", "off"]),
});

function Settings({ team, onSaved }: { team: Team; onSaved: (t: Team) => void }) {
  const { can } = useSession();
  const form = useForm<z.infer<typeof settingsSchema>>({
    resolver: zodResolver(settingsSchema),
    defaultValues: { name: team.name, models: team.models, self_join: team.self_join, store_bodies: storeBodiesOf(team.store_bodies) },
  });
  const { errors, isSubmitting, isDirty } = form.formState;
  const write = can("teams:write");
  return (
    <Card>
      <CardHeader>
        <CardTitle>Settings</CardTitle>
        <CardDescription>What its members and keys may use.</CardDescription>
      </CardHeader>
      <CardContent>
        <form
          className="grid gap-4"
          noValidate
          onSubmit={form.handleSubmit(async (v) => {
            try {
              const saved = await data(
                api.PATCH("/admin/v1/teams/{id}", {
                  params: { path: { id: team.id } },
                  body: {
                    ...(v.name !== team.name ? { name: v.name } : {}),
                    ...(JSON.stringify(v.models) !== JSON.stringify(team.models) ? { models: v.models } : {}),
                    ...(v.self_join !== team.self_join ? { self_join: v.self_join } : {}),
                    ...(v.store_bodies !== storeBodiesOf(team.store_bodies) ? { store_bodies: v.store_bodies } : {}),
                  },
                }),
              );
              toast.success("Saved");
              form.reset({ name: saved.name, models: saved.models, self_join: saved.self_join, store_bodies: storeBodiesOf(saved.store_bodies) });
              onSaved(saved);
            } catch (e) {
              toast.error(e instanceof Error ? e.message : "Could not save.");
            }
          })}
        >
          <Field id="ts-name" label="Name" error={errors.name?.message}>
            <Input disabled={!write} {...described("ts-name", errors.name?.message)} {...form.register("name")} />
          </Field>
          <Field id="ts-models" label="Models" hint="Empty: every model its organization allows.">
            <Controller control={form.control} name="models" render={({ field }) => <ListInput id="ts-models" value={field.value} onChange={field.onChange} describedBy="ts-models-hint" />} />
          </Field>
          <div className="flex items-center gap-2">
            <Controller control={form.control} name="self_join" render={({ field }) => <Checkbox id="ts-self" disabled={!write} checked={field.value} onCheckedChange={(v) => field.onChange(v === true)} />} />
            <Label htmlFor="ts-self">Members of its organization may join by themselves</Label>
          </div>
          <Field id="ts-bodies" label="Prompts and answers in the request log" hint="Never keep them wins over any key's choice.">
            <Controller control={form.control} name="store_bodies" render={({ field }) => <StoreBodiesSelect id="ts-bodies" disabled={!write} value={field.value} onChange={field.onChange} />} />
          </Field>
          {write && (
            <div className="flex justify-end">
              <Button type="submit" disabled={isSubmitting || !isDirty}>
                {isSubmitting && <LoaderCircleIcon className="animate-spin" />} Save
              </Button>
            </div>
          )}
        </form>
      </CardContent>
    </Card>
  );
}

// -------------------------------------------------------------------------------------------------
// The team's own models
// -------------------------------------------------------------------------------------------------

const teamModelSchema = z.object({
  name: z.string().trim().min(1, "What the team's callers ask for.").max(200).refine((v) => !/[*:]/.test(v), { message: "Without `*` or `:`." }),
  provider: z.string().min(1, "Choose a provider."),
  model: z.string().trim().min(1, "The provider's name for the model."),
  api_base: z.string().trim(),
  api_key: z.string().min(1, "The team's own key: the gateway's is never used for these."),
});

function TeamModels({ team }: { team: Team }) {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [adding, setAdding] = useState(false);
  const models = useQuery({
    queryKey: ["team", team.id, "models"],
    queryFn: () => data(api.GET("/admin/v1/teams/{id}/models", { params: { path: { id: team.id } } })),
    retry: false,
  });
  const providers = useQuery({ queryKey: ["providers"], queryFn: () => data(api.GET("/admin/v1/providers")), enabled: adding, retry: false });
  const form = useForm<z.infer<typeof teamModelSchema>>({ resolver: zodResolver(teamModelSchema), defaultValues: { name: "", provider: "openai", model: "", api_base: "", api_key: "" } });
  const { errors, isSubmitting } = form.formState;
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["team", team.id, "models"] });
  const write = can("models:write");

  return (
    <Card>
      <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-2">
        <div className="space-y-1">
          <CardTitle>The team&apos;s own models</CardTitle>
          <CardDescription>Models the team brings with its own credentials. Only its members and keys can reach them.</CardDescription>
        </div>
        {write && (
          <Button size="sm" variant="outline" onClick={() => setAdding(true)}>
            <PlusIcon /> Add a model
          </Button>
        )}
      </CardHeader>
      <CardContent>
        {models.error ? (
          models.error instanceof ApiError && models.error.status === 403 ? (
            <p className="text-sm text-muted-foreground">{models.error.detail}</p>
          ) : (
            <ErrorState error={models.error} retry={() => models.refetch()} />
          )
        ) : models.isPending ? (
          <Skeleton className="h-16" />
        ) : models.data.data.length === 0 ? (
          <p className="text-sm text-muted-foreground">None.</p>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>Provider and model</TableHead>
                <TableHead>Credentials</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {models.data.data.map((m) => (
                <TableRow key={m.id}>
                  <TableCell className="font-medium">{m.name}</TableCell>
                  <TableCell>
                    <span className="text-muted-foreground">{m.provider}</span> · <span className="font-mono text-xs">{m.model}</span>
                  </TableCell>
                  <TableCell className="text-muted-foreground">{[m.has_api_key && "API key", ...m.credential_names].filter(Boolean).join(", ")}</TableCell>
                  <TableCell className="text-right">
                    {write && (
                      <Button
                        variant="ghost"
                        size="icon"
                        aria-label={`Remove ${m.name}`}
                        onClick={() =>
                          confirm({
                            title: `Remove ${m.name}?`,
                            body: "The team's callers can no longer reach it.",
                            confirm: "Remove",
                            destructive: true,
                            done: "Removed",
                            action: async () => {
                              await data(api.DELETE("/admin/v1/teams/{id}/models/{model_id}", { params: { path: { id: team.id, model_id: m.id } } }));
                              refresh();
                            },
                          })
                        }
                      >
                        <Trash2Icon />
                      </Button>
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}
      </CardContent>
      <Dialog open={adding} onOpenChange={setAdding}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Add a model for {team.name}</DialogTitle>
            <DialogDescription>Its address must be one this gateway allows teams to use.</DialogDescription>
          </DialogHeader>
          <form
            className="grid gap-4"
            noValidate
            onSubmit={form.handleSubmit(async (v) => {
              try {
                await data(
                  api.POST("/admin/v1/teams/{id}/models", {
                    params: { path: { id: team.id } },
                    body: { name: v.name, provider: v.provider, model: v.model, api_base: v.api_base || null, api_key: v.api_key },
                  }),
                );
                toast.success(`Added ${v.name}`);
                form.reset();
                setAdding(false);
                refresh();
              } catch (e) {
                toast.error(e instanceof Error ? e.message : "Could not add the model.");
              }
            })}
          >
            <Field id="tm-name" label="Name" hint="What the team's callers ask for." error={errors.name?.message}>
              <Input {...described("tm-name", errors.name?.message, true)} {...form.register("name")} />
            </Field>
            <Field id="tm-provider" label="Provider" error={errors.provider?.message}>
              <Controller
                control={form.control}
                name="provider"
                render={({ field }) => (
                  <Select value={field.value} onValueChange={field.onChange}>
                    <SelectTrigger id="tm-provider">
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {(providers.data?.data ?? [{ id: "openai" }]).map((p) => (
                        <SelectItem key={p.id} value={p.id}>
                          {p.id}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                )}
              />
            </Field>
            <Field id="tm-model" label="The provider's model" error={errors.model?.message}>
              <Input {...described("tm-model", errors.model?.message)} {...form.register("model")} />
            </Field>
            <Field id="tm-base" label="Address" hint="Optional for providers on the public internet.">
              <Input placeholder="https://…" {...described("tm-base", undefined, true)} {...form.register("api_base")} />
            </Field>
            <Field id="tm-key" label="API key" error={errors.api_key?.message}>
              <Input type="password" autoComplete="off" {...described("tm-key", errors.api_key?.message)} {...form.register("api_key")} />
            </Field>
            <div className="flex justify-end">
              <Button type="submit" disabled={isSubmitting}>
                {isSubmitting && <LoaderCircleIcon className="animate-spin" />} Add the model
              </Button>
            </div>
          </form>
        </DialogContent>
      </Dialog>
      {dialog}
    </Card>
  );
}

// -------------------------------------------------------------------------------------------------
// The page
// -------------------------------------------------------------------------------------------------

export default function TeamPage() {
  const { id } = useParams<{ id: string }>();
  const router = useRouter();
  const queryClient = useQueryClient();
  const { can } = useSession();
  const { confirm, dialog } = useConfirm();
  const team = useQuery({ queryKey: ["team", id], queryFn: () => data(api.GET("/admin/v1/teams/{id}", { params: { path: { id } } })) });
  const orgs = useOrganizations(can("organizations:read"));

  if (team.error)
    return (
      <>
        <Back />
        <ErrorState error={team.error} retry={() => team.refetch()} />
      </>
    );
  if (team.isPending) return <Skeleton className="h-96" />;
  const t = team.data;
  const org = orgs.data?.data.find((o) => o.id === t.organization_id);
  const setTeam = (saved: Team) => {
    queryClient.setQueryData(["team", id], saved);
    queryClient.invalidateQueries({ queryKey: ["teams"] });
  };

  return (
    <>
      <Back />
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="space-y-1">
          <h1 className="flex items-center gap-3 text-2xl font-semibold tracking-tight">
            {t.name} {t.blocked && <Badge variant="destructive">Blocked</Badge>}
          </h1>
          <p className="text-sm text-muted-foreground">
            {org ? (
              <>
                In{" "}
                <Link href={`/organizations/${org.id}`} className="underline-offset-4 hover:underline">
                  {org.name}
                </Link>
              </>
            ) : t.organization_id ? (
              "In an organization"
            ) : (
              "Not in an organization"
            )}
          </p>
          <RelatedLinks requests={`team_id=${t.id}`} usage={`team=${t.id}`} audit={{ href: `object_type=team&object_id=${t.id}`, label: "Its history" }} />
        </div>
        {can("teams:write") && (
          <div className="flex gap-2">
            <Button
              variant="outline"
              onClick={() =>
                confirm({
                  title: t.blocked ? `Unblock ${t.name}?` : `Block ${t.name}?`,
                  body: t.blocked ? "Its keys work again." : "Every request through its keys is refused until it is unblocked.",
                  confirm: t.blocked ? "Unblock" : "Block",
                  done: t.blocked ? "Unblocked" : "Blocked",
                  action: async () => setTeam(await data(api.PATCH("/admin/v1/teams/{id}", { params: { path: { id } }, body: { blocked: !t.blocked } }))),
                })
              }
            >
              {t.blocked ? <CircleCheckIcon /> : <BanIcon />} {t.blocked ? "Unblock" : "Block"}
            </Button>
            <Button
              variant="destructive"
              onClick={() =>
                confirm({
                  title: `Delete ${t.name}?`,
                  body: "Only a team without members, keys or models can be deleted. This cannot be undone.",
                  confirm: "Delete",
                  destructive: true,
                  done: "Deleted",
                  action: async () => {
                    await data(api.DELETE("/admin/v1/teams/{id}", { params: { path: { id } } }));
                    queryClient.invalidateQueries({ queryKey: ["teams"] });
                    router.push("/teams");
                  },
                })
              }
            >
              <Trash2Icon /> Delete
            </Button>
          </div>
        )}
      </div>
      <Settings key={t.updated_at} team={t} onSaved={setTeam} />
      <Members scope={{ type: "team", id: t.id, name: t.name }} />
      <TeamModels team={t} />
      <EntityLimits entity={{ entity_type: "team", entity_id: t.id }} what="this team" />
      <EntityGuardrails type="team" id={t.id} what="this team" />
      <KeysCard owner={{ team_id: t.id }} description="Keys whose spend and limits count toward this team." empty="Create one under Keys and choose this team." />
      {dialog}
    </>
  );
}

function Back() {
  return (
    <Link href="/teams" className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
      <ArrowLeftIcon className="size-4" /> Teams
    </Link>
  );
}
