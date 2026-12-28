"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PlusIcon, Trash2Icon } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { EntityPicker, type Entity } from "@/components/entity-picker";
import { described, Field } from "@/components/forms/field";
import { useTargetNames } from "@/components/guardrails/target-names";
import { ErrorState } from "@/components/states";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";

interface GroupBinding {
  id: string;
  provider: string | null;
  group_name: string;
  role_id: string | null;
  scope_type: "instance" | "organization" | "team" | "project";
  scope_id: string | null;
  team_member: boolean;
  created_at: string;
}

type ScopeType = GroupBinding["scope_type"];
const SCOPES: { value: ScopeType; label: string }[] = [
  { value: "instance", label: "The whole gateway" },
  { value: "organization", label: "An organization" },
  { value: "team", label: "A team" },
  { value: "project", label: "A project" },
];

function useRoles() {
  return useQuery({
    queryKey: ["roles"],
    queryFn: async () => (await data(api.GET("/admin/v1/roles"))) as unknown as { data: { id: string; name: string }[] },
  });
}

/** People in a provider's group hold a role, or belong to a team, for as long as the provider says so. */
export function GroupBindings() {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [adding, setAdding] = useState(false);
  const roles = useRoles();
  const list = useQuery({
    queryKey: ["group-bindings"],
    queryFn: async () => (await data(api.GET("/admin/v1/group_bindings", { params: { query: { limit: "200" } } }))) as unknown as { data: GroupBinding[] },
  });
  const rows = list.data?.data ?? [];
  const names = useTargetNames(rows.map((b) => ({ target_type: b.scope_type, target_id: b.scope_id })));
  const roleName = (id: string) => roles.data?.data.find((r) => r.id === id)?.name ?? id;
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["group-bindings"] });

  return (
    <Card id="groups">
      <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-4">
        <div className="grid gap-1.5">
          <CardTitle>Group bindings</CardTitle>
          <CardDescription>Members of a group at a sign-on provider hold a role, or belong to a team, for as long as the provider says they are in it.</CardDescription>
        </div>
        {can("roles:write") && (
          <Button variant="outline" onClick={() => setAdding(true)}>
            <PlusIcon /> Add a binding
          </Button>
        )}
      </CardHeader>
      <CardContent>
        {list.error ? (
          <ErrorState error={list.error} retry={() => list.refetch()} />
        ) : rows.length === 0 ? (
          <p className="text-sm text-muted-foreground">No groups are bound.</p>
        ) : (
          <Table aria-label="Group bindings">
            <TableHeader>
              <TableRow>
                <TableHead>Group</TableHead>
                <TableHead>From</TableHead>
                <TableHead>Gives</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((b) => {
                const where = names.label(b.scope_type, b.scope_id ?? "");
                const gives = [b.role_id && `${roleName(b.role_id)} on ${where}`, b.team_member && `membership of ${where}`].filter(Boolean).join(", and ");
                return (
                  <TableRow key={b.id} data-testid={`binding-${b.group_name}`}>
                    <TableCell className="font-mono">{b.group_name}</TableCell>
                    <TableCell className="max-w-56 truncate text-muted-foreground" title={b.provider ?? undefined}>
                      {b.provider ?? "Any provider"}
                    </TableCell>
                    <TableCell>{gives}</TableCell>
                    <TableCell className="text-right">
                      {can("roles:write") && (
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Remove the binding for ${b.group_name}`}
                          onClick={() =>
                            confirm({
                              title: `Remove the binding for ${b.group_name}?`,
                              body: "Members of the group lose what it gave them the next time they sign in.",
                              confirm: "Remove",
                              destructive: true,
                              done: "Binding removed",
                              action: async () => {
                                await data(api.DELETE("/admin/v1/group_bindings/{id}", { params: { path: { id: b.id } } }));
                                await refresh();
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
        <DialogContent className="sm:max-w-lg">
          <DialogHeader>
            <DialogTitle>Bind a group</DialogTitle>
            <DialogDescription>It applies from each member&apos;s next sign-in.</DialogDescription>
          </DialogHeader>
          {adding && (
            <BindingForm
              roles={roles.data?.data ?? []}
              onSaved={() => {
                setAdding(false);
                void refresh();
              }}
            />
          )}
        </DialogContent>
      </Dialog>
      {dialog}
    </Card>
  );
}

function BindingForm({ roles, onSaved }: { roles: { id: string; name: string }[]; onSaved: () => void }) {
  const [group, setGroup] = useState("");
  const [provider, setProvider] = useState("");
  const [role, setRole] = useState("none");
  const [scope, setScope] = useState<ScopeType>("team");
  const [target, setTarget] = useState<Entity | null>(null);
  const [member, setMember] = useState(false);
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const errors: Record<string, string> = {};
  if (!group.trim()) errors.group = "The group's name as the provider sends it.";
  if (scope !== "instance" && !target) errors.scope = "Choose where.";
  if (role === "none" && !member) errors.role = "Give a role, team membership, or both.";
  const shown = tried ? errors : {};

  async function save() {
    setTried(true);
    if (Object.keys(errors).length > 0) return;
    setBusy(true);
    try {
      await data(
        api.POST("/admin/v1/group_bindings", {
          body: {
            group: group.trim(),
            ...(provider.trim() ? { provider: provider.trim() } : {}),
            ...(role !== "none" ? { role } : {}),
            scope_type: scope,
            ...(scope !== "instance" ? { scope_id: target!.entity_id } : {}),
            team_member: scope === "team" && member,
          } as never,
        }),
      );
      toast.success("Group bound");
      onSaved();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not bind the group");
    } finally {
      setBusy(false);
    }
  }

  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={(e) => {
        e.preventDefault();
        void save();
      }}
    >
      <Field id="b-group" label="Group" error={shown.group}>
        <Input {...described("b-group", shown.group)} value={group} autoComplete="off" onChange={(e) => setGroup(e.target.value)} />
      </Field>
      <Field id="b-provider" label="Provider" hint="Its issuer URL. Leave blank for any provider this gateway accepts.">
        <Input {...described("b-provider", undefined, true)} value={provider} placeholder="https://" autoComplete="off" onChange={(e) => setProvider(e.target.value)} />
      </Field>
      <Field id="b-scope" label="Where" error={shown.scope}>
        <Select
          value={scope}
          onValueChange={(v) => {
            setScope(v as ScopeType);
            setTarget(null);
            if (v !== "team") setMember(false);
          }}
        >
          <SelectTrigger id="b-scope">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {SCOPES.map((s) => (
              <SelectItem key={s.value} value={s.value}>
                {s.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </Field>
      {scope !== "instance" && <EntityPicker key={scope} value={target} onChange={setTarget} types={[scope]} hideType idPrefix="b-target" />}
      <Field id="b-role" label="Role" error={shown.role}>
        <Select value={role} onValueChange={setRole}>
          <SelectTrigger id="b-role">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="none">No role</SelectItem>
            {roles.map((r) => (
              <SelectItem key={r.id} value={r.id}>
                {r.name}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </Field>
      {scope === "team" && (
        <div className="flex items-center gap-2">
          <Checkbox id="b-member" checked={member} onCheckedChange={(v) => setMember(v === true)} />
          <Label htmlFor="b-member" className="font-normal">
            Members of the group belong to the team
          </Label>
        </div>
      )}
      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />}
          Bind
        </Button>
      </div>
    </form>
  );
}
