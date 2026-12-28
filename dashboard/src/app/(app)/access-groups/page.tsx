"use client";

import { useInfiniteQuery, useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PencilIcon, PlusIcon, Trash2Icon } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { CopyButton } from "@/components/copy-button";
import { described, Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Grants } from "@/components/tools/grants";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { ApiError, api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { groupProblems, type GroupForm } from "@/lib/access-groups";
import type { Hub } from "@/lib/hub";
import { useOrganizations } from "@/lib/organizations";

type Group = Schemas["AccessGroup"];
const SHARED = "shared";

function ModelList({ models }: { models: string[] }) {
  if (models.length === 0) return <span className="text-muted-foreground">None</span>;
  return (
    <div className="flex max-w-96 flex-wrap gap-1">
      {models.map((m) => (
        <Badge key={m} variant="secondary" className="font-mono font-normal">
          {m}
        </Badge>
      ))}
    </div>
  );
}

export default function AccessGroupsPage() {
  const { can, canAt } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [editing, setEditing] = useState<Group | "new" | null>(null);
  const [granting, setGranting] = useState<Group | null>(null);
  const orgs = useOrganizations(can("organizations:read"));
  const orgName = (id?: string | null) => orgs.data?.data.find((o) => o.id === id)?.name ?? "An organization";
  const groups = useInfiniteQuery({
    queryKey: ["access-groups"],
    initialPageParam: undefined as string | undefined,
    queryFn: ({ pageParam }) => data(api.GET("/admin/v1/access_groups", { params: { query: { limit: "100", ...(pageParam ? { cursor: pageParam } : {}) } } })),
    getNextPageParam: (last) => (last.has_more ? (last.next_cursor ?? undefined) : undefined),
  });
  const fromFile = useQuery({ queryKey: ["config-access-groups"], queryFn: () => data(api.GET("/admin/v1/model_access_groups")), enabled: can("models:read"), retry: false });
  const rows = groups.data?.pages.flatMap((p) => p.data) ?? [];
  const writableFor = (g: Group) => canAt("access_groups:write", g.organization_id ? { type: "organization", id: g.organization_id } : { type: "instance" });
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["access-groups"] });

  return (
    <div className="space-y-6">
      <PageHeader
        title="Access groups"
        description="Models and MCP servers given a name together. Whatever is allowed a group may use every model in it, and a budget or limit on a group counts them all; a grant of a group reaches every server in it."
        actions={
          can("access_groups:write") && (
            <Button onClick={() => setEditing("new")}>
              <PlusIcon /> Add a group
            </Button>
          )
        }
      />
      {groups.error ? (
        <ErrorState error={groups.error} retry={() => groups.refetch()} />
      ) : groups.isPending ? (
        <Skeleton className="h-48" />
      ) : rows.length === 0 ? (
        <EmptyState title="No access groups added here">Add one to allow several models with one name. Those in the configuration file are below.</EmptyState>
      ) : (
        <div className="rounded-lg border">
          <Table aria-label="Access groups">
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>Models</TableHead>
                <TableHead>MCP servers</TableHead>
                <TableHead>Belongs to</TableHead>
                <TableHead>Allow it as</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((g) => (
                <TableRow key={g.id} data-testid={`group-${g.name}`}>
                  <TableCell>
                    <div className="font-medium">{g.name}</div>
                    {g.description && <div className="max-w-64 truncate text-xs text-muted-foreground">{g.description}</div>}
                  </TableCell>
                  <TableCell>
                    <ModelList models={g.models} />
                  </TableCell>
                  <TableCell>
                    <ModelList models={g.mcp_servers} />
                    {g.mcp_servers.length > 0 && can("mcp_servers:read") && (
                      <Button variant="link" size="sm" className="h-auto px-0" onClick={() => setGranting(granting?.id === g.id ? null : g)}>
                        {granting?.id === g.id ? "Hide grants" : "Who may use them"}
                      </Button>
                    )}
                  </TableCell>
                  <TableCell>{g.organization_id ? orgName(g.organization_id) : <Badge variant="outline">Shared</Badge>}</TableCell>
                  <TableCell>
                    <div className="flex items-center gap-2">
                      <code className="text-xs" data-testid={`reference-${g.name}`}>
                        group:{g.id}
                      </code>
                      <CopyButton value={`group:${g.id}`} label={`Copy the reference to ${g.name}`} />
                    </div>
                  </TableCell>
                  <TableCell className="text-right">
                    {writableFor(g) && (
                      <div className="flex justify-end gap-1">
                        <Button variant="ghost" size="icon" aria-label={`Edit ${g.name}`} onClick={() => setEditing(g)}>
                          <PencilIcon />
                        </Button>
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Delete ${g.name}`}
                          onClick={() =>
                            confirm({
                              title: `Delete ${g.name}?`,
                              body: "Only a group nothing is allowed is deleted. One still in an allow-list stays, so nobody loses models by surprise.",
                              confirm: "Delete",
                              destructive: true,
                              done: "Group deleted",
                              action: async () => {
                                try {
                                  await data(api.DELETE("/admin/v1/access_groups/{id}", { params: { path: { id: g.id } } }));
                                } catch (e) {
                                  if (e instanceof ApiError && e.status === 409) throw new Error(`${g.name} is still allowed or granted somewhere: take group:${g.id} out of those allow-lists and grants first.`);
                                  throw e;
                                }
                                await refresh();
                              },
                            })
                          }
                        >
                          <Trash2Icon />
                        </Button>
                      </div>
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}
      {granting && (
        <Grants
          key={granting.id}
          objectType="mcp_server"
          objectId={`group:${granting.id}`}
          title={`Who may use the MCP servers in ${granting.name}`}
          canGrant={canAt("mcp_servers:write", granting.organization_id ? { type: "organization", id: granting.organization_id } : { type: "instance" })}
        />
      )}
      {groups.hasNextPage && (
        <div className="flex justify-center">
          <Button variant="outline" onClick={() => groups.fetchNextPage()} disabled={groups.isFetchingNextPage}>
            More
          </Button>
        </div>
      )}

      {can("models:read") && (
        <Card id="from-file">
          <CardHeader>
            <CardTitle>In the configuration file</CardTitle>
            <CardDescription>Named on model groups with access_groups, and changed there. Allow one as group:&lt;name&gt;.</CardDescription>
          </CardHeader>
          <CardContent>
            {fromFile.error ? (
              <ErrorState error={fromFile.error} retry={() => fromFile.refetch()} />
            ) : (fromFile.data?.data.length ?? 0) === 0 ? (
              <p className="text-sm text-muted-foreground">None.</p>
            ) : (
              <Table aria-label="Access groups in the configuration file">
                <TableHeader>
                  <TableRow>
                    <TableHead>Allow it as</TableHead>
                    <TableHead>Models</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {fromFile.data!.data.map((g) => (
                    <TableRow key={g.name} data-testid={`file-group-${g.name}`}>
                      <TableCell className="font-mono">group:{g.name}</TableCell>
                      <TableCell>
                        <ModelList models={g.models} />
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            )}
          </CardContent>
        </Card>
      )}

      <Dialog open={editing !== null} onOpenChange={(open) => !open && setEditing(null)}>
        <DialogContent className="sm:max-w-lg">
          <DialogHeader>
            <DialogTitle>{editing === "new" ? "Add an access group" : `Edit ${editing?.name ?? ""}`}</DialogTitle>
            <DialogDescription>Whatever is allowed the group may use each model in it, at once.</DialogDescription>
          </DialogHeader>
          {editing !== null && (
            <GroupFormBody
              group={editing === "new" ? undefined : editing}
              onSaved={() => {
                setEditing(null);
                void refresh();
              }}
            />
          )}
        </DialogContent>
      </Dialog>
      {dialog}
    </div>
  );
}

function GroupFormBody({ group, onSaved }: { group?: Group; onSaved: () => void }) {
  const { can, canAt } = useSession();
  const shared = canAt("access_groups:write", { type: "instance" });
  const orgs = useOrganizations(can("organizations:read"));
  const hub = useQuery({ queryKey: ["model-hub"], queryFn: async () => (await data(api.GET("/admin/v1/model_hub"))) as unknown as Hub });
  const servers = useQuery({ queryKey: ["mcp-servers"], queryFn: () => data(api.GET("/admin/v1/mcp_servers")), enabled: can("mcp_servers:read"), retry: false });
  const [f, setF] = useState<GroupForm>({
    name: group?.name ?? "",
    description: group?.description ?? "",
    models: group?.models ?? [],
    mcpServers: group?.mcp_servers ?? [],
    owner: group ? (group.organization_id ?? SHARED) : shared ? SHARED : "",
  });
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const errors = tried ? groupProblems(f) : {};
  const set = <K extends keyof GroupForm>(k: K, v: GroupForm[K]) => setF((x) => ({ ...x, [k]: v }));

  async function save() {
    setTried(true);
    if (Object.keys(groupProblems(f)).length > 0) return;
    setBusy(true);
    try {
      const description = f.description.trim();
      if (group) {
        await data(api.PATCH("/admin/v1/access_groups/{id}", { params: { path: { id: group.id } }, body: { name: f.name.trim(), description, models: f.models, mcp_servers: f.mcpServers } as never }));
      } else {
        await data(
          api.POST("/admin/v1/access_groups", {
            body: { name: f.name.trim(), models: f.models, mcp_servers: f.mcpServers, ...(description ? { description } : {}), ...(f.owner !== SHARED ? { organization_id: f.owner } : {}) } as never,
          }),
        );
      }
      toast.success(group ? "Group saved" : "Group added");
      onSaved();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not save the group");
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
      <Field id="g-name" label="Name" error={errors.name}>
        <Input {...described("g-name", errors.name)} value={f.name} autoComplete="off" onChange={(e) => set("name", e.target.value)} />
      </Field>
      <Field id="g-description" label="Description" hint="Optional.">
        <Textarea {...described("g-description", undefined, true)} value={f.description} onChange={(e) => set("description", e.target.value)} />
      </Field>
      <Field id="g-models" label="Models" hint="Model names, or patterns such as openai/*. Not other groups." error={errors.models}>
        <ListInput
          id="g-models"
          value={f.models}
          onChange={(v) => set("models", v)}
          suggestions={(hub.data?.data ?? []).map((m) => m.name)}
          invalid={!!errors.models}
          describedBy={errors.models ? "g-models-error" : "g-models-hint"}
        />
      </Field>
      <Field id="g-servers" label="MCP servers" hint="Granted together by granting group:<id> to a key, team, project or organization." error={errors.mcpServers}>
        <ListInput
          id="g-servers"
          value={f.mcpServers}
          onChange={(v) => set("mcpServers", v)}
          suggestions={(servers.data?.data ?? []).filter((s) => !s.organization_id || s.organization_id === (f.owner === SHARED ? null : f.owner)).map((s) => s.name)}
          invalid={!!errors.mcpServers}
          describedBy={errors.mcpServers ? "g-servers-error" : "g-servers-hint"}
        />
      </Field>
      {!group && (
        <Field id="g-owner" label="Belongs to" hint={f.owner === SHARED ? "Anyone may be allowed a shared group." : "Only that organization's keys, teams and projects may be allowed it."} error={errors.owner}>
          <Select value={f.owner} onValueChange={(v) => set("owner", v)}>
            <SelectTrigger id="g-owner" aria-invalid={!!errors.owner}>
              <SelectValue placeholder="Choose an organization" />
            </SelectTrigger>
            <SelectContent>
              {shared && <SelectItem value={SHARED}>Shared by everyone</SelectItem>}
              {(orgs.data?.data ?? [])
                .filter((o) => canAt("access_groups:write", { type: "organization", id: o.id }))
                .map((o) => (
                  <SelectItem key={o.id} value={o.id}>
                    {o.name}
                  </SelectItem>
                ))}
            </SelectContent>
          </Select>
        </Field>
      )}
      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />}
          {group ? "Save" : "Add group"}
        </Button>
      </div>
    </form>
  );
}
