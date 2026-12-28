"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowLeftIcon, BanIcon, CircleCheckIcon, LoaderCircleIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useParams, useRouter } from "next/navigation";
import { Controller, useForm } from "react-hook-form";
import { toast } from "sonner";
import { z } from "zod";
import { useConfirm } from "@/components/confirm";
import { described, Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { EntityGuardrails } from "@/components/guardrails/entity-guardrails";
import { EntityLimits } from "@/components/limits/entity-limits";
import { Members } from "@/components/members";
import { RelatedLinks } from "@/components/related-links";
import { ErrorState } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";

type Organization = Schemas["Organization"];

const settingsSchema = z.object({
  name: z.string().trim().min(1, "Name the organization.").max(200),
  models: z.array(z.string()),
});

function Settings({ org, onSaved }: { org: Organization; onSaved: (o: Organization) => void }) {
  const { canAt } = useSession();
  const form = useForm<z.infer<typeof settingsSchema>>({ resolver: zodResolver(settingsSchema), defaultValues: { name: org.name, models: org.models } });
  const { errors, isSubmitting, isDirty } = form.formState;
  const write = canAt("organizations:write", { type: "organization", id: org.id });
  // Its models are its ceiling, so they are set from above: by the instance's administrators.
  const ceiling = canAt("organizations:write", { type: "instance" });
  return (
    <Card>
      <CardHeader>
        <CardTitle>Settings</CardTitle>
        <CardDescription>The most its teams, keys and customers may use.</CardDescription>
      </CardHeader>
      <CardContent>
        <form
          className="grid gap-4"
          noValidate
          onSubmit={form.handleSubmit(async (v) => {
            try {
              const saved = await data(
                api.PATCH("/admin/v1/organizations/{id}", {
                  params: { path: { id: org.id } },
                  body: {
                    ...(v.name !== org.name ? { name: v.name } : {}),
                    ...(JSON.stringify(v.models) !== JSON.stringify(org.models) ? { models: v.models } : {}),
                  },
                }),
              );
              toast.success("Saved");
              form.reset({ name: saved.name, models: saved.models });
              onSaved(saved);
            } catch (e) {
              toast.error(e instanceof Error ? e.message : "Could not save.");
            }
          })}
        >
          <Field id="os-name" label="Name" error={errors.name?.message}>
            <Input disabled={!write} {...described("os-name", errors.name?.message)} {...form.register("name")} />
          </Field>
          {ceiling ? (
            <Field id="os-models" label="Models" hint="Empty: every model.">
              <Controller control={form.control} name="models" render={({ field }) => <ListInput id="os-models" value={field.value} onChange={field.onChange} describedBy="os-models-hint" />} />
            </Field>
          ) : (
            <div className="grid gap-1.5 text-sm">
              <span className="font-medium">Models</span>
              <span className="text-muted-foreground">{org.models.length ? org.models.join(", ") : "Every model"} · set by the instance&apos;s administrators</span>
            </div>
          )}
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

function Teams({ org }: { org: Organization }) {
  const teams = useQuery({
    queryKey: ["teams", "list", org.id, undefined],
    queryFn: () => data(api.GET("/admin/v1/teams", { params: { query: { organization_id: org.id, limit: "100" } } })),
  });
  return (
    <Card>
      <CardHeader>
        <CardTitle>Teams</CardTitle>
        <CardDescription>Create teams under Teams, choosing this organization.</CardDescription>
      </CardHeader>
      <CardContent>
        {teams.error ? (
          <ErrorState error={teams.error} retry={() => teams.refetch()} />
        ) : teams.isPending ? (
          <Skeleton className="h-16" />
        ) : teams.data.data.length === 0 ? (
          <p className="text-sm text-muted-foreground">None yet.</p>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>Models</TableHead>
                <TableHead>Status</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {teams.data.data.map((t) => (
                <TableRow key={t.id}>
                  <TableCell className="font-medium">
                    <Link href={`/teams/${t.id}`} className="underline-offset-4 hover:underline">
                      {t.name}
                    </Link>
                  </TableCell>
                  <TableCell className="max-w-64 truncate text-muted-foreground">{t.models.length ? t.models.join(", ") : "Every model"}</TableCell>
                  <TableCell>{t.blocked ? <Badge variant="destructive">Blocked</Badge> : <Badge variant="success">Active</Badge>}</TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}
        {teams.data?.has_more && <p className="mt-2 text-xs text-muted-foreground">The first 100 are shown.</p>}
      </CardContent>
    </Card>
  );
}

function Customers({ org }: { org: Organization }) {
  const { can } = useSession();
  const customers = useQuery({
    queryKey: ["customers", "list", org.id, undefined],
    queryFn: () => data(api.GET("/admin/v1/customers", { params: { query: { organization_id: org.id, limit: "100" } } })),
    enabled: can("customers:read"),
  });
  if (!can("customers:read")) return null;
  return (
    <Card>
      <CardHeader>
        <CardTitle>Customers</CardTitle>
        <CardDescription>The end customers it serves, as its callers name them.</CardDescription>
      </CardHeader>
      <CardContent>
        {customers.error ? (
          <ErrorState error={customers.error} retry={() => customers.refetch()} />
        ) : customers.isPending ? (
          <Skeleton className="h-16" />
        ) : customers.data.data.length === 0 ? (
          <p className="text-sm text-muted-foreground">None yet.</p>
        ) : (
          <ul className="flex flex-wrap gap-2">
            {customers.data.data.map((c) => (
              <li key={c.id}>
                <Badge variant={c.blocked ? "destructive" : "outline"} className="font-mono">
                  {c.name ? `${c.name} · ${c.external_id}` : c.external_id}
                </Badge>
              </li>
            ))}
          </ul>
        )}
        <Link href={`/customers?organization=${org.id}`} className="mt-3 inline-block text-sm underline-offset-4 hover:underline">
          Manage its customers
        </Link>
      </CardContent>
    </Card>
  );
}

export default function OrganizationPage() {
  const { id } = useParams<{ id: string }>();
  const router = useRouter();
  const queryClient = useQueryClient();
  const { canAt } = useSession();
  const { confirm, dialog } = useConfirm();
  const org = useQuery({ queryKey: ["organization", id], queryFn: () => data(api.GET("/admin/v1/organizations/{id}", { params: { path: { id } } })) });

  if (org.error)
    return (
      <>
        <Back />
        <ErrorState error={org.error} retry={() => org.refetch()} />
      </>
    );
  if (org.isPending) return <Skeleton className="h-96" />;
  const o = org.data;
  const setOrg = (saved: Organization) => {
    queryClient.setQueryData(["organization", id], saved);
    queryClient.invalidateQueries({ queryKey: ["organizations"] });
  };
  const instance = canAt("organizations:write", { type: "instance" });

  return (
    <>
      <Back />
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="space-y-1">
          <h1 className="flex items-center gap-3 text-2xl font-semibold tracking-tight">
            {o.name} {o.blocked && <Badge variant="destructive">Blocked</Badge>}
          </h1>
          <RelatedLinks requests={`organization_id=${o.id}`} usage={`organization=${o.id}`} audit={{ href: `object_type=organization&object_id=${o.id}`, label: "Its history" }} />
        </div>
        {instance && (
          <div className="flex gap-2">
            <Button
              variant="outline"
              onClick={() =>
                confirm({
                  title: o.blocked ? `Unblock ${o.name}?` : `Block ${o.name}?`,
                  body: o.blocked ? "Its keys, and its teams' keys, work again." : "Every request through its keys, and its teams' keys, is refused until it is unblocked.",
                  confirm: o.blocked ? "Unblock" : "Block",
                  done: o.blocked ? "Unblocked" : "Blocked",
                  action: async () => setOrg(await data(api.PATCH("/admin/v1/organizations/{id}", { params: { path: { id } }, body: { blocked: !o.blocked } }))),
                })
              }
            >
              {o.blocked ? <CircleCheckIcon /> : <BanIcon />} {o.blocked ? "Unblock" : "Block"}
            </Button>
            <Button
              variant="destructive"
              onClick={() =>
                confirm({
                  title: `Delete ${o.name}?`,
                  body: "Only an organization without teams or customers can be deleted. Its members stay as people, without it. This cannot be undone.",
                  confirm: "Delete",
                  destructive: true,
                  done: "Deleted",
                  action: async () => {
                    await data(api.DELETE("/admin/v1/organizations/{id}", { params: { path: { id } } }));
                    queryClient.invalidateQueries({ queryKey: ["organizations"] });
                    router.push("/organizations");
                  },
                })
              }
            >
              <Trash2Icon /> Delete
            </Button>
          </div>
        )}
      </div>
      <Settings key={o.updated_at} org={o} onSaved={setOrg} />
      <Members scope={{ type: "organization", id: o.id, name: o.name }} />
      <EntityLimits entity={{ entity_type: "organization", entity_id: o.id }} what="this organization" />
      <EntityGuardrails type="organization" id={o.id} what="this organization" />
      <Teams org={o} />
      <Customers org={o} />
      {dialog}
    </>
  );
}

function Back() {
  return (
    <Link href="/organizations" className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
      <ArrowLeftIcon className="size-4" /> Organizations
    </Link>
  );
}
