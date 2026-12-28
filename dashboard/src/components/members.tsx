"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PlusIcon, SearchIcon, Trash2Icon, UserPlusIcon } from "lucide-react";
import Link from "next/link";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { Field } from "@/components/forms/field";
import { ErrorState } from "@/components/states";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";

/** Where people are members: a team or an organization. Roles bound here apply here only. */
export interface MemberScope {
  type: "team" | "organization";
  id: string;
  name: string;
}

const COPY = {
  team: {
    permission: "teams.members:write",
    description: "A role here applies to this team only.",
    removed: "They lose this team's access and their role in it. Their keys stay.",
  },
  organization: {
    permission: "organizations.members:write",
    description: "A role here applies to the organization and every team in it.",
    removed: "Their role in it ends. Their keys, and their places in its teams, stay.",
  },
} as const;

function listMembers(scope: MemberScope) {
  const params = { params: { path: { id: scope.id } } };
  return scope.type === "team" ? data(api.GET("/admin/v1/teams/{id}/members", params)) : data(api.GET("/admin/v1/organizations/{id}/members", params));
}

function addMember(scope: MemberScope, userId: string) {
  const req = { params: { path: { id: scope.id } }, body: { user_id: userId } };
  return scope.type === "team" ? data(api.POST("/admin/v1/teams/{id}/members", req)) : data(api.POST("/admin/v1/organizations/{id}/members", req));
}

function removeMember(scope: MemberScope, userId: string) {
  const req = { params: { path: { id: scope.id, user_id: userId } } };
  return scope.type === "team"
    ? data(api.DELETE("/admin/v1/teams/{id}/members/{user_id}", req))
    : data(api.DELETE("/admin/v1/organizations/{id}/members/{user_id}", req));
}

function AddMember({ scope, roles, onDone }: { scope: MemberScope; roles: Schemas["Role"][]; onDone: () => void }) {
  const [q, setQ] = useState("");
  const [applied, setApplied] = useState("");
  const [role, setRole] = useState(scope.type === "team" ? "developer" : "viewer");
  const [busy, setBusy] = useState<string | null>(null);
  const users = useQuery({
    queryKey: ["users", "search", applied],
    queryFn: () => data(api.GET("/admin/v1/users", { params: { query: { q: applied, limit: "20" } } })),
    enabled: applied.length > 0,
  });
  async function add(userId: string) {
    setBusy(userId);
    try {
      await addMember(scope, userId);
      if (role !== "none") {
        await data(api.POST("/admin/v1/role_bindings", { body: { user_id: userId, role, scope_type: scope.type, scope_id: scope.id } }));
      }
      toast.success("Added");
      onDone();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not add them.");
    } finally {
      setBusy(null);
    }
  }
  return (
    <div className="grid gap-4">
      <form
        className="flex gap-2"
        role="search"
        onSubmit={(e) => {
          e.preventDefault();
          setApplied(q.trim());
        }}
      >
        <div className="relative flex-1">
          <SearchIcon className="pointer-events-none absolute top-2.5 left-2.5 size-4 text-muted-foreground" aria-hidden />
          <Input aria-label="Find people by name or email" placeholder="Name or email" className="pl-8" value={q} onChange={(e) => setQ(e.target.value)} autoFocus />
        </div>
        <Button type="submit" variant="secondary">
          Find
        </Button>
      </form>
      <Field id="am-role" label={`Their role in the ${scope.type}`}>
        <Select value={role} onValueChange={setRole}>
          <SelectTrigger id="am-role">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="none">Member only</SelectItem>
            {roles.map((r) => (
              <SelectItem key={r.id} value={r.id}>
                {r.name}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </Field>
      {users.isFetching && <Skeleton className="h-24" />}
      {users.error && <ErrorState error={users.error} />}
      {users.data && users.data.data.length === 0 && <p className="text-sm text-muted-foreground">Nobody matches. Invite them under Users first.</p>}
      {users.data && users.data.data.length > 0 && (
        <ul className="grid gap-1">
          {users.data.data.map((u) => (
            <li key={u.id} className="flex items-center justify-between gap-2 rounded-md border px-3 py-2">
              <span className="min-w-0 truncate">
                {u.name ? `${u.name} · ` : ""}
                <span className="text-muted-foreground">{u.email}</span>
              </span>
              <Button size="sm" onClick={() => add(u.id)} disabled={busy !== null}>
                {busy === u.id ? <LoaderCircleIcon className="animate-spin" /> : <PlusIcon />} Add
              </Button>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

/** The members of a team or organization, their role there, and adding and removing them. */
export function Members({ scope }: { scope: MemberScope }) {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [adding, setAdding] = useState(false);
  const members = useQuery({ queryKey: [scope.type, scope.id, "members"], queryFn: () => listMembers(scope) });
  const bindings = useQuery({
    queryKey: [scope.type, scope.id, "bindings"],
    queryFn: () => data(api.GET("/admin/v1/role_bindings", { params: { query: { scope_type: scope.type, scope_id: scope.id } } })),
  });
  const roles = useQuery({ queryKey: ["roles"], queryFn: () => data(api.GET("/admin/v1/roles")) });
  const refresh = () => {
    queryClient.invalidateQueries({ queryKey: [scope.type, scope.id, "members"] });
    queryClient.invalidateQueries({ queryKey: [scope.type, scope.id, "bindings"] });
  };
  const copy = COPY[scope.type];
  const write = can(copy.permission);
  const roleList = roles.data?.data ?? [];
  const roleName = (id: string) => roleList.find((r) => r.id === id)?.name ?? id;

  async function changeRole(userId: string, role: string) {
    const current = (bindings.data?.data ?? []).filter((b) => b.user_id === userId);
    try {
      // The new role first, so a refusal leaves the old one in place.
      if (role !== "none") {
        await data(api.POST("/admin/v1/role_bindings", { body: { user_id: userId, role, scope_type: scope.type, scope_id: scope.id } }));
      }
      for (const b of current) await data(api.DELETE("/admin/v1/role_bindings/{id}", { params: { path: { id: b.id } } }));
      toast.success("Role changed");
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not change the role.");
    }
    refresh();
  }

  return (
    <Card>
      <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-2">
        <div className="space-y-1">
          <CardTitle>Members</CardTitle>
          <CardDescription>{copy.description}</CardDescription>
        </div>
        {write && (
          <Button size="sm" variant="outline" onClick={() => setAdding(true)}>
            <UserPlusIcon /> Add people
          </Button>
        )}
      </CardHeader>
      <CardContent>
        {members.error ? (
          <ErrorState error={members.error} retry={() => members.refetch()} />
        ) : members.isPending ? (
          <Skeleton className="h-24" />
        ) : members.data.data.length === 0 ? (
          <p className="text-sm text-muted-foreground">Nobody yet.</p>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Person</TableHead>
                <TableHead>Role</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {members.data.data.map((u) => {
                const theirs = (bindings.data?.data ?? []).filter((b) => b.user_id === u.id);
                const current = theirs[0]?.role_id ?? "none";
                return (
                  <TableRow key={u.id}>
                    <TableCell>
                      <div className="font-medium">
                        {can("users:read") ? (
                          <Link href={`/users/${u.id}`} className="underline-offset-4 hover:underline">
                            {u.name || u.email}
                          </Link>
                        ) : (
                          u.name || u.email
                        )}
                      </div>
                      {u.name && <div className="text-xs text-muted-foreground">{u.email}</div>}
                    </TableCell>
                    <TableCell>
                      {write && can("roles:write") ? (
                        <Select value={current} onValueChange={(v) => changeRole(u.id, v)}>
                          <SelectTrigger className="w-44" aria-label={`Role of ${u.email}`}>
                            <SelectValue />
                          </SelectTrigger>
                          <SelectContent>
                            <SelectItem value="none">Member only</SelectItem>
                            {roleList.map((r) => (
                              <SelectItem key={r.id} value={r.id}>
                                {r.name}
                              </SelectItem>
                            ))}
                          </SelectContent>
                        </Select>
                      ) : (
                        <span>{theirs.length ? theirs.map((b) => roleName(b.role_id)).join(", ") : "Member"}</span>
                      )}
                    </TableCell>
                    <TableCell className="text-right">
                      {write && (
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Remove ${u.email}`}
                          onClick={() =>
                            confirm({
                              title: `Remove ${u.email} from ${scope.name}?`,
                              body: copy.removed,
                              confirm: "Remove",
                              destructive: true,
                              done: "Removed",
                              action: async () => {
                                await removeMember(scope, u.id);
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
                );
              })}
            </TableBody>
          </Table>
        )}
      </CardContent>
      <Dialog open={adding} onOpenChange={setAdding}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Add people to {scope.name}</DialogTitle>
            <DialogDescription>People who already have an account.</DialogDescription>
          </DialogHeader>
          <AddMember
            scope={scope}
            roles={roleList}
            onDone={() => {
              setAdding(false);
              refresh();
            }}
          />
        </DialogContent>
      </Dialog>
      {dialog}
    </Card>
  );
}
