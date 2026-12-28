"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowLeftIcon, BanIcon, CircleCheckIcon, KeySquareIcon, LoaderCircleIcon, PlusIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useParams, useRouter } from "next/navigation";
import { useState } from "react";
import { Controller, useForm } from "react-hook-form";
import { toast } from "sonner";
import { z } from "zod";
import { useConfirm } from "@/components/confirm";
import { EraseRequests } from "@/components/requests/erase-requests";
import { described, Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { KeysCard } from "@/components/keys/keys-card";
import { EntityLimits } from "@/components/limits/entity-limits";
import { SecretReveal } from "@/components/secret-reveal";
import { RelatedLinks } from "@/components/related-links";
import { ErrorState } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { dateTime } from "@/lib/format";

type User = Schemas["User"];
type Memberships = Schemas["Memberships"];

const settingsSchema = z.object({
  name: z.string().trim().max(200, "At most 200 characters."),
  models: z.array(z.string()),
});

function Settings({ user, onSaved }: { user: User; onSaved: (u: User) => void }) {
  const { can, canAt } = useSession();
  const form = useForm<z.infer<typeof settingsSchema>>({ resolver: zodResolver(settingsSchema), defaultValues: { name: user.name ?? "", models: user.models } });
  const { errors, isSubmitting, isDirty } = form.formState;
  const write = can("users:write");
  // A person's models limit them everywhere, so only the instance's administrators set them.
  const instance = canAt("users:write", { type: "instance" });
  return (
    <Card>
      <CardHeader>
        <CardTitle>Settings</CardTitle>
        <CardDescription>Joined {dateTime(user.created_at)}.</CardDescription>
      </CardHeader>
      <CardContent>
        <form
          className="grid gap-4"
          noValidate
          onSubmit={form.handleSubmit(async (v) => {
            try {
              const saved = await data(
                api.PATCH("/admin/v1/users/{id}", {
                  params: { path: { id: user.id } },
                  body: {
                    ...(v.name !== (user.name ?? "") ? { name: v.name } : {}),
                    ...(JSON.stringify(v.models) !== JSON.stringify(user.models) ? { models: v.models } : {}),
                  },
                }),
              );
              toast.success("Saved");
              form.reset({ name: saved.name ?? "", models: saved.models });
              onSaved(saved);
            } catch (e) {
              toast.error(e instanceof Error ? e.message : "Could not save.");
            }
          })}
        >
          <Field id="us-name" label="Name" error={errors.name?.message}>
            <Input disabled={!write} {...described("us-name", errors.name?.message)} {...form.register("name")} />
          </Field>
          {instance ? (
            <Field id="us-models" label="Models" hint="The most their keys may reach, wherever they are. Empty: no limit of their own.">
              <Controller control={form.control} name="models" render={({ field }) => <ListInput id="us-models" value={field.value} onChange={field.onChange} describedBy="us-models-hint" />} />
            </Field>
          ) : (
            <div className="grid gap-1.5 text-sm">
              <span className="font-medium">Models</span>
              <span className="text-muted-foreground">{user.models.length ? user.models.join(", ") : "No limit of their own"}</span>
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

function BelongsTo({ memberships }: { memberships?: Memberships }) {
  return (
    <Card>
      <CardHeader>
        <CardTitle>Belongs to</CardTitle>
        <CardDescription>Add or remove them from an organization&apos;s or a team&apos;s page.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-3 text-sm">
        {!memberships ? (
          <Skeleton className="h-12" />
        ) : (
          <>
            <div>
              <div className="mb-1 font-medium">Organizations</div>
              {memberships.organizations.length === 0 ? (
                <span className="text-muted-foreground">None you can see.</span>
              ) : (
                <ul className="flex flex-wrap gap-2">
                  {memberships.organizations.map((o) => (
                    <li key={o.id}>
                      <Link href={`/organizations/${o.id}`} className="underline-offset-4 hover:underline">
                        {o.name}
                      </Link>
                    </li>
                  ))}
                </ul>
              )}
            </div>
            <div>
              <div className="mb-1 font-medium">Teams</div>
              {memberships.teams.length === 0 ? (
                <span className="text-muted-foreground">None you can see.</span>
              ) : (
                <ul className="flex flex-wrap gap-2">
                  {memberships.teams.map((t) => (
                    <li key={t.id}>
                      <Link href={`/teams/${t.id}`} className="underline-offset-4 hover:underline">
                        {t.name}
                      </Link>
                    </li>
                  ))}
                </ul>
              )}
            </div>
          </>
        )}
      </CardContent>
    </Card>
  );
}

function Roles({ user, memberships }: { user: User; memberships?: Memberships }) {
  const { canAt } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [role, setRole] = useState("");
  const [busy, setBusy] = useState(false);
  const bindings = useQuery({
    queryKey: ["user", user.id, "bindings"],
    queryFn: () => data(api.GET("/admin/v1/role_bindings", { params: { query: { user_id: user.id } } })),
  });
  const roles = useQuery({ queryKey: ["roles"], queryFn: () => data(api.GET("/admin/v1/roles")) });
  const roleName = (id: string) => roles.data?.data.find((r) => r.id === id)?.name ?? id;
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["user", user.id, "bindings"] });
  const grantHere = canAt("roles:write", { type: "instance" });

  function where(b: Schemas["RoleBinding"]) {
    switch (b.scope_type) {
      case "instance":
        return <span>The whole gateway</span>;
      case "organization": {
        const o = memberships?.organizations.find((x) => x.id === b.scope_id);
        return o ? <Link href={`/organizations/${o.id}`} className="underline-offset-4 hover:underline">{o.name}</Link> : <span className="text-muted-foreground">An organization</span>;
      }
      case "team": {
        const t = memberships?.teams.find((x) => x.id === b.scope_id);
        return t ? <Link href={`/teams/${t.id}`} className="underline-offset-4 hover:underline">{t.name}</Link> : <span className="text-muted-foreground">A team</span>;
      }
      default:
        return <span className="text-muted-foreground">A project</span>;
    }
  }

  async function grant() {
    setBusy(true);
    try {
      await data(api.POST("/admin/v1/role_bindings", { body: { user_id: user.id, role, scope_type: "instance" } }));
      toast.success(`${roleName(role)} across the gateway`);
      setRole("");
      refresh();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not give the role.");
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle>Roles</CardTitle>
        <CardDescription>What they may do, and where. Roles in an organization or team are given on its page.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4">
        {bindings.error ? (
          <ErrorState error={bindings.error} retry={() => bindings.refetch()} />
        ) : bindings.isPending ? (
          <Skeleton className="h-16" />
        ) : bindings.data.data.length === 0 ? (
          <p className="text-sm text-muted-foreground">None you can see.</p>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Role</TableHead>
                <TableHead>Where</TableHead>
                <TableHead>Since</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {bindings.data.data.map((b) => (
                <TableRow key={b.id}>
                  <TableCell className="font-medium">{roleName(b.role_id)}</TableCell>
                  <TableCell>{where(b)}</TableCell>
                  <TableCell className="text-muted-foreground">{dateTime(b.created_at)}</TableCell>
                  <TableCell className="text-right">
                    <Button
                      variant="ghost"
                      size="icon"
                      aria-label={`Take away ${roleName(b.role_id)}`}
                      onClick={() =>
                        confirm({
                          title: `Take away ${roleName(b.role_id)}?`,
                          body: "It ends at once, for their sessions and their keys.",
                          confirm: "Take it away",
                          destructive: true,
                          done: "Taken away",
                          action: async () => {
                            await data(api.DELETE("/admin/v1/role_bindings/{id}", { params: { path: { id: b.id } } }));
                            refresh();
                          },
                        })
                      }
                    >
                      <Trash2Icon />
                    </Button>
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}
        {grantHere && (
          <div className="flex flex-wrap items-end gap-2">
            <Field id="ur-role" label="Give a role across the whole gateway">
              <Select value={role} onValueChange={setRole}>
                <SelectTrigger id="ur-role" className="w-56">
                  <SelectValue placeholder="Choose a role" />
                </SelectTrigger>
                <SelectContent>
                  {(roles.data?.data ?? []).map((r) => (
                    <SelectItem key={r.id} value={r.id}>
                      {r.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Field>
            <Button variant="outline" disabled={!role || busy} onClick={grant}>
              {busy ? <LoaderCircleIcon className="animate-spin" /> : <PlusIcon />} Give it
            </Button>
          </div>
        )}
      </CardContent>
      {dialog}
    </Card>
  );
}

export default function UserPage() {
  const { id } = useParams<{ id: string }>();
  const router = useRouter();
  const queryClient = useQueryClient();
  const { canAt, me } = useSession();
  const { confirm, dialog } = useConfirm();
  const [resetLink, setResetLink] = useState<string | null>(null);
  const user = useQuery({ queryKey: ["user", id], queryFn: () => data(api.GET("/admin/v1/users/{id}", { params: { path: { id } } })) });
  const memberships = useQuery({
    queryKey: ["user", id, "memberships"],
    queryFn: () => data(api.GET("/admin/v1/users/{id}/memberships", { params: { path: { id } } })),
  });

  if (user.error)
    return (
      <>
        <Back />
        <ErrorState error={user.error} retry={() => user.refetch()} />
      </>
    );
  if (user.isPending) return <Skeleton className="h-96" />;
  const u = user.data;
  const setUser = (saved: User) => {
    queryClient.setQueryData(["user", id], saved);
    queryClient.invalidateQueries({ queryKey: ["users"] });
  };
  const instance = canAt("users:write", { type: "instance" });
  // Whoever can reset a password can become that person, so only the instance's owners may.
  const reset = canAt("roles:write", { type: "instance" });
  const self = me.user?.id === u.id;
  const erase = canAt("requests:delete", { type: "instance" });

  return (
    <>
      <Back />
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="space-y-1">
          <h1 className="flex items-center gap-3 text-2xl font-semibold tracking-tight">
            {u.name || u.email} {u.blocked && <Badge variant="destructive">Blocked</Badge>}
          </h1>
          {u.name && <p className="text-sm text-muted-foreground">{u.email}</p>}
          <RelatedLinks requests={`user_id=${u.id}`} usage={`user=${u.id}`} audit={{ href: `actor_id=${u.id}`, label: "What they changed" }} />
        </div>
        <div className="flex flex-wrap gap-2">
          {erase && <EraseRequests target={{ user_id: u.id }} label={u.email} />}
          {reset && !self && (
            <Button
              variant="outline"
              onClick={() =>
                confirm({
                  title: `Give ${u.email} a password reset link?`,
                  body: "It works once and soon expires. Anyone holding it can set their password, so pass it on only to them.",
                  confirm: "Make the link",
                  action: async () => {
                    const made = await data(api.POST("/admin/v1/users/{id}/password_resets", { params: { path: { id } } }));
                    setResetLink(`${window.location.origin}/reset-password?token=${encodeURIComponent(made.token)}`);
                  },
                })
              }
            >
              <KeySquareIcon /> Password reset link
            </Button>
          )}
          {instance && !self && (
            <Button
              variant="outline"
              onClick={() =>
                confirm({
                  title: u.blocked ? `Unblock ${u.email}?` : `Block ${u.email}?`,
                  body: u.blocked ? "They can sign in again, and their keys work." : "They cannot sign in, and every request through their keys is refused, until they are unblocked.",
                  confirm: u.blocked ? "Unblock" : "Block",
                  done: u.blocked ? "Unblocked" : "Blocked",
                  action: async () => setUser(await data(api.PATCH("/admin/v1/users/{id}", { params: { path: { id } }, body: { blocked: !u.blocked } }))),
                })
              }
            >
              {u.blocked ? <CircleCheckIcon /> : <BanIcon />} {u.blocked ? "Unblock" : "Block"}
            </Button>
          )}
          {instance && !self && (
            <Button
              variant="destructive"
              onClick={() =>
                confirm({
                  title: `Delete ${u.email}?`,
                  body: "Only someone without keys can be deleted. Their memberships and roles go with them. This cannot be undone.",
                  confirm: "Delete",
                  destructive: true,
                  done: "Deleted",
                  action: async () => {
                    await data(api.DELETE("/admin/v1/users/{id}", { params: { path: { id } } }));
                    queryClient.invalidateQueries({ queryKey: ["users"] });
                    router.push("/users");
                  },
                })
              }
            >
              <Trash2Icon /> Delete
            </Button>
          )}
        </div>
      </div>
      <Settings key={u.updated_at} user={u} onSaved={setUser} />
      <BelongsTo memberships={memberships.data} />
      <Roles user={u} memberships={memberships.data} />
      <EntityLimits entity={{ entity_type: "user", entity_id: u.id }} what="this person" />
      <KeysCard owner={{ user_id: u.id }} description="Keys that act as this person." empty="Create one under Keys and choose this person." />
      <SecretReveal
        secret={resetLink}
        title="Their password reset link"
        description="Pass this link on to them yourself. It is shown only now."
        warning="Whoever opens this link can set this person's password, until it is used or expires."
        onDone={() => setResetLink(null)}
      />
      {dialog}
    </>
  );
}

function Back() {
  return (
    <Link href="/users" className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
      <ArrowLeftIcon className="size-4" /> Users
    </Link>
  );
}
