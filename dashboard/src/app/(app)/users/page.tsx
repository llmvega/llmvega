"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { keepPreviousData, useQuery, useQueryClient } from "@tanstack/react-query";
import { FileUpIcon, LoaderCircleIcon, MailPlusIcon, SearchIcon, UserPlusIcon, XIcon } from "lucide-react";
import Link from "next/link";
import { useRouter } from "next/navigation";
import { useState } from "react";
import { Controller, useForm } from "react-hook-form";
import { toast } from "sonner";
import { z } from "zod";
import { useConfirm } from "@/components/confirm";
import { described, Field } from "@/components/forms/field";
import { SecretReveal } from "@/components/secret-reveal";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { ImportPeople } from "@/components/users/import-people";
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
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { dateTime, relative } from "@/lib/format";
import { useOrganizations } from "@/lib/organizations";

type Invitation = Schemas["Invitation"];

const email = z.string().trim().min(1, "Their email address.").email("An email address, such as ada@example.com.");

const inviteSchema = z.object({
  email,
  organization_id: z.string(),
  team_id: z.string(),
  role: z.string(),
  days: z
    .string()
    .trim()
    .refine((v) => /^\d+$/.test(v) && Number(v) >= 1 && Number(v) <= 30, { message: "A whole number of days, from 1 to 30." }),
  send_email: z.boolean(),
});
type InviteValues = z.infer<typeof inviteSchema>;

function useTeams(enabled: boolean) {
  return useQuery({
    queryKey: ["teams", "all"],
    queryFn: () => data(api.GET("/admin/v1/teams", { params: { query: { limit: "200" } } })),
    enabled,
  });
}

function Invite({ onDone }: { onDone: (made: Schemas["InvitationWithToken"]) => void }) {
  const { can } = useSession();
  const orgs = useOrganizations(can("organizations:read"));
  const teams = useTeams(can("teams:read"));
  const roles = useQuery({ queryKey: ["roles"], queryFn: () => data(api.GET("/admin/v1/roles")) });
  const form = useForm<InviteValues>({
    resolver: zodResolver(inviteSchema),
    defaultValues: { email: "", organization_id: "", team_id: "", role: "none", days: "7", send_email: true },
  });
  const { errors, isSubmitting } = form.formState;
  const org = form.watch("organization_id");
  const teamList = (teams.data?.data ?? []).filter((t) => !org || t.organization_id === org);
  const scope = form.watch("team_id") ? "team" : org ? "organization" : "instance";
  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={form.handleSubmit(async (v) => {
        try {
          const made = await data(
            api.POST("/admin/v1/invitations", {
              body: {
                email: v.email,
                organization_id: v.organization_id || null,
                team_id: v.team_id || null,
                role: v.role === "none" ? null : v.role,
                expires_in_secs: Number(v.days) * 24 * 3600,
                send_email: v.send_email,
              },
            }),
          );
          onDone(made);
        } catch (e) {
          toast.error(e instanceof Error ? e.message : "Could not invite them.");
        }
      })}
    >
      <Field id="i-email" label="Email" error={errors.email?.message}>
        <Input type="email" autoFocus autoComplete="off" {...described("i-email", errors.email?.message)} {...form.register("email")} />
      </Field>
      <div className="grid gap-4 sm:grid-cols-2">
        {(orgs.data?.data.length ?? 0) > 0 && (
          <Field id="i-org" label="Organization" hint="Optional: they join it on accepting.">
            <Controller
              control={form.control}
              name="organization_id"
              render={({ field }) => (
                <Select
                  value={field.value || "none"}
                  onValueChange={(v) => {
                    field.onChange(v === "none" ? "" : v);
                    form.setValue("team_id", "");
                  }}
                >
                  <SelectTrigger id="i-org" aria-describedby="i-org-hint">
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="none">None</SelectItem>
                    {orgs.data!.data.map((o) => (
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
        {(teams.data?.data.length ?? 0) > 0 && (
          <Field id="i-team" label="Team" hint="Optional: they join it on accepting.">
            <Controller
              control={form.control}
              name="team_id"
              render={({ field }) => (
                <Select value={field.value || "none"} onValueChange={(v) => field.onChange(v === "none" ? "" : v)}>
                  <SelectTrigger id="i-team" aria-describedby="i-team-hint">
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="none">None</SelectItem>
                    {teamList.map((t) => (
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
      </div>
      <div className="grid gap-4 sm:grid-cols-2">
        <Field id="i-role" label="Role" hint={`Held in the ${scope === "instance" ? "whole gateway" : scope}. No more than you hold there.`}>
          <Controller
            control={form.control}
            name="role"
            render={({ field }) => (
              <Select value={field.value} onValueChange={field.onChange}>
                <SelectTrigger id="i-role" aria-describedby="i-role-hint">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="none">No role</SelectItem>
                  {(roles.data?.data ?? []).map((r) => (
                    <SelectItem key={r.id} value={r.id}>
                      {r.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            )}
          />
        </Field>
        <Field id="i-days" label="Valid for (days)" error={errors.days?.message}>
          <Input inputMode="numeric" {...described("i-days", errors.days?.message)} {...form.register("days")} />
        </Field>
      </div>
      <div className="flex items-center gap-2">
        <Controller control={form.control} name="send_email" render={({ field }) => <Checkbox id="i-send" checked={field.value} onCheckedChange={(v) => field.onChange(v === true)} />} />
        <Label htmlFor="i-send">Email them the link, if this gateway can send mail</Label>
      </div>
      <div className="flex justify-end">
        <Button type="submit" disabled={isSubmitting}>
          {isSubmitting && <LoaderCircleIcon className="animate-spin" />} Invite them
        </Button>
      </div>
    </form>
  );
}

const addSchema = z.object({ email, name: z.string().trim().max(200, "At most 200 characters."), organization_id: z.string() });

/** An account without a password, for people who sign in through single sign-on. */
function AddAccount({ onDone }: { onDone: (id: string) => void }) {
  const { can } = useSession();
  const orgs = useOrganizations(can("organizations:read"));
  const form = useForm<z.infer<typeof addSchema>>({ resolver: zodResolver(addSchema), defaultValues: { email: "", name: "", organization_id: "" } });
  const { errors, isSubmitting } = form.formState;
  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={form.handleSubmit(async (v) => {
        try {
          const user = await data(api.POST("/admin/v1/users", { body: { email: v.email, name: v.name || null, organization_id: v.organization_id || null } }));
          toast.success(`Added ${user.email}`);
          onDone(user.id);
        } catch (e) {
          toast.error(e instanceof Error ? e.message : "Could not add the account.");
        }
      })}
    >
      <Field id="a-email" label="Email" error={errors.email?.message}>
        <Input type="email" autoFocus autoComplete="off" {...described("a-email", errors.email?.message)} {...form.register("email")} />
      </Field>
      <Field id="a-name" label="Name" hint="Optional." error={errors.name?.message}>
        <Input {...described("a-name", errors.name?.message, true)} {...form.register("name")} />
      </Field>
      {(orgs.data?.data.length ?? 0) > 0 && (
        <Field id="a-org" label="Organization" hint="Optional.">
          <Controller
            control={form.control}
            name="organization_id"
            render={({ field }) => (
              <Select value={field.value || "none"} onValueChange={(v) => field.onChange(v === "none" ? "" : v)}>
                <SelectTrigger id="a-org" aria-describedby="a-org-hint">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="none">None</SelectItem>
                  {orgs.data!.data.map((o) => (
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
      <p className="text-xs text-muted-foreground">They have no password: they sign in through single sign-on, or with a reset link you give them from their page.</p>
      <div className="flex justify-end">
        <Button type="submit" disabled={isSubmitting}>
          {isSubmitting && <LoaderCircleIcon className="animate-spin" />} Add the account
        </Button>
      </div>
    </form>
  );
}

function invitationStatus(i: Invitation, now = Date.now()) {
  if (i.accepted_at) return { label: "Accepted", variant: "success" as const };
  if (i.revoked_at) return { label: "Revoked", variant: "secondary" as const };
  if (new Date(i.expires_at).getTime() <= now) return { label: "Expired", variant: "secondary" as const };
  return { label: "Pending", variant: "outline" as const };
}

function Invitations() {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const orgs = useOrganizations(can("organizations:read"));
  const teams = useTeams(can("teams:read"));
  const [cursors, setCursors] = useState<(string | undefined)[]>([undefined]);
  const cursor = cursors[cursors.length - 1];
  const invitations = useQuery({
    queryKey: ["invitations", cursor],
    queryFn: () => data(api.GET("/admin/v1/invitations", { params: { query: { limit: "50", ...(cursor ? { cursor } : {}) } } })),
    placeholderData: keepPreviousData,
  });
  const where = (i: Invitation) => {
    const team = i.team_id && teams.data?.data.find((t) => t.id === i.team_id)?.name;
    const org = i.organization_id && orgs.data?.data.find((o) => o.id === i.organization_id)?.name;
    if (i.team_id) return `Team ${team ?? "—"}`;
    if (i.organization_id) return `Organization ${org ?? "—"}`;
    return "The gateway";
  };
  return (
    <Card data-testid="invitations">
      <CardHeader>
        <CardTitle>Invitations</CardTitle>
        <CardDescription>Oldest first, and whether each was taken up.</CardDescription>
      </CardHeader>
      <CardContent>
        {invitations.error ? (
          <ErrorState error={invitations.error} retry={() => invitations.refetch()} />
        ) : invitations.isPending ? (
          <Skeleton className="h-16" />
        ) : invitations.data.data.length === 0 ? (
          <p className="text-sm text-muted-foreground">None.</p>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Email</TableHead>
                <TableHead>Into</TableHead>
                <TableHead>Role</TableHead>
                <TableHead>Status</TableHead>
                <TableHead>Expires</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {invitations.data.data.map((i) => {
                const status = invitationStatus(i);
                return (
                  <TableRow key={i.id}>
                    <TableCell className="font-medium">{i.email}</TableCell>
                    <TableCell className="text-muted-foreground">{where(i)}</TableCell>
                    <TableCell className="text-muted-foreground">{i.role_id ?? "—"}</TableCell>
                    <TableCell>
                      <Badge variant={status.variant}>{status.label}</Badge>
                    </TableCell>
                    <TableCell className="text-muted-foreground">{status.label === "Pending" ? relative(i.expires_at) : dateTime(i.expires_at)}</TableCell>
                    <TableCell className="text-right">
                      {status.label === "Pending" && (
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Revoke the invitation for ${i.email}`}
                          onClick={() =>
                            confirm({
                              title: `Revoke the invitation for ${i.email}?`,
                              body: "Its link stops working. Invite them again to give them a new one.",
                              confirm: "Revoke",
                              destructive: true,
                              done: "Revoked",
                              action: async () => {
                                await data(api.DELETE("/admin/v1/invitations/{id}", { params: { path: { id: i.id } } }));
                                queryClient.invalidateQueries({ queryKey: ["invitations"] });
                              },
                            })
                          }
                        >
                          <XIcon />
                        </Button>
                      )}
                    </TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        )}
        {(cursors.length > 1 || invitations.data?.has_more) && (
          <div className="mt-3 flex justify-end gap-2">
            <Button variant="outline" size="sm" disabled={cursors.length === 1} onClick={() => setCursors((c) => c.slice(0, -1))}>
              Previous
            </Button>
            <Button
              variant="outline"
              size="sm"
              disabled={!invitations.data?.has_more}
              onClick={() => setCursors((c) => [...c, invitations.data?.next_cursor ?? undefined])}
            >
              Next
            </Button>
          </div>
        )}
      </CardContent>
      {dialog}
    </Card>
  );
}

export default function UsersPage() {
  const { can } = useSession();
  const router = useRouter();
  const queryClient = useQueryClient();
  const [q, setQ] = useState("");
  const [applied, setApplied] = useState("");
  const [cursors, setCursors] = useState<(string | undefined)[]>([undefined]);
  const [dialogOpen, setDialogOpen] = useState<"invite" | "add" | "import" | null>(null);
  const [link, setLink] = useState<string | null>(null);
  const cursor = cursors[cursors.length - 1];
  const users = useQuery({
    queryKey: ["users", "list", applied, cursor],
    queryFn: () => data(api.GET("/admin/v1/users", { params: { query: { limit: "50", ...(applied ? { q: applied } : {}), ...(cursor ? { cursor } : {}) } } })),
    placeholderData: keepPreviousData,
  });
  const invite = can("invitations:write");

  return (
    <>
      <PageHeader
        title="Users"
        description="The people who sign in, and what they belong to."
        actions={
          <div className="flex gap-2">
            {can("users:write") && (
              <Button variant="outline" onClick={() => setDialogOpen("import")}>
                <FileUpIcon /> Import from CSV
              </Button>
            )}
            {can("users:write") && (
              <Button variant="outline" onClick={() => setDialogOpen("add")}>
                <UserPlusIcon /> Add an account
              </Button>
            )}
            {invite && (
              <Button onClick={() => setDialogOpen("invite")}>
                <MailPlusIcon /> Invite someone
              </Button>
            )}
          </div>
        }
      />
      <form
        className="flex max-w-md gap-2"
        role="search"
        onSubmit={(e) => {
          e.preventDefault();
          setApplied(q.trim());
          setCursors([undefined]);
        }}
      >
        <div className="relative flex-1">
          <SearchIcon className="pointer-events-none absolute top-2.5 left-2.5 size-4 text-muted-foreground" aria-hidden />
          <Input aria-label="Search by name or email" placeholder="Name or email" className="pl-8" value={q} onChange={(e) => setQ(e.target.value)} />
        </div>
        <Button type="submit" variant="secondary">
          Search
        </Button>
      </form>
      {users.error ? (
        <ErrorState error={users.error} retry={() => users.refetch()} />
      ) : users.isPending ? (
        <Skeleton className="h-60" />
      ) : users.data.data.length === 0 ? (
        <EmptyState title={applied ? "Nobody matches" : "Nobody yet"}>{applied ? "Try part of their name or email address." : "Invite people to give them an account."}</EmptyState>
      ) : (
        <>
          <div className="rounded-lg border">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Person</TableHead>
                  <TableHead>Models</TableHead>
                  <TableHead>Status</TableHead>
                  <TableHead>Joined</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {users.data.data.map((u) => (
                  <TableRow key={u.id}>
                    <TableCell>
                      <Link href={`/users/${u.id}`} className="font-medium underline-offset-4 hover:underline">
                        {u.name || u.email}
                      </Link>
                      {u.name && <div className="text-xs text-muted-foreground">{u.email}</div>}
                    </TableCell>
                    <TableCell className="max-w-64 truncate text-muted-foreground">{u.models.length ? u.models.join(", ") : "No limit of their own"}</TableCell>
                    <TableCell>{u.blocked ? <Badge variant="destructive">Blocked</Badge> : <Badge variant="success">Active</Badge>}</TableCell>
                    <TableCell className="text-muted-foreground">{dateTime(u.created_at)}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
          <div className="flex justify-end gap-2">
            <Button variant="outline" size="sm" disabled={cursors.length === 1} onClick={() => setCursors((c) => c.slice(0, -1))}>
              Previous
            </Button>
            <Button variant="outline" size="sm" disabled={!users.data.has_more} onClick={() => setCursors((c) => [...c, users.data.next_cursor ?? undefined])}>
              Next
            </Button>
          </div>
        </>
      )}
      {invite && <Invitations />}
      <Dialog open={dialogOpen !== null} onOpenChange={(open) => !open && setDialogOpen(null)}>
        {dialogOpen && (
          <DialogContent className={dialogOpen === "invite" ? "sm:max-w-xl" : dialogOpen === "import" ? "sm:max-w-3xl" : undefined}>
            <DialogHeader>
              <DialogTitle>{dialogOpen === "invite" ? "Invite someone" : dialogOpen === "import" ? "Import people" : "Add an account"}</DialogTitle>
              <DialogDescription>
                {dialogOpen === "invite"
                  ? "They choose their own password when they accept."
                  : dialogOpen === "import"
                    ? "Accounts for everyone in a spreadsheet, for people who sign in through single sign-on."
                    : "For people who sign in through single sign-on."}
              </DialogDescription>
            </DialogHeader>
            {dialogOpen === "invite" ? (
              <Invite
                onDone={(made) => {
                  setDialogOpen(null);
                  queryClient.invalidateQueries({ queryKey: ["invitations"] });
                  if (made.email_sent) toast.success(`Invitation emailed to ${made.email}`);
                  else setLink(`${window.location.origin}/accept-invitation?token=${encodeURIComponent(made.token)}`);
                }}
              />
            ) : dialogOpen === "import" ? (
              <ImportPeople onDone={() => queryClient.invalidateQueries({ queryKey: ["users"] })} />
            ) : (
              <AddAccount
                onDone={(id) => {
                  setDialogOpen(null);
                  queryClient.invalidateQueries({ queryKey: ["users"] });
                  router.push(`/users/${id}`);
                }}
              />
            )}
          </DialogContent>
        )}
      </Dialog>
      <SecretReveal
        secret={link}
        title="Their invitation link"
        description="No email was sent: pass this link on yourself. It is shown only now."
        warning="Whoever opens this link can create the account, until it expires or you revoke it."
        onDone={() => setLink(null)}
      />
    </>
  );
}
