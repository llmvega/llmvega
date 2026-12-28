"use client";

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { BanIcon, CircleCheckIcon, EllipsisIcon, PencilIcon, PlugZapIcon, PlusIcon, RefreshCwIcon, SearchIcon, Trash2Icon } from "lucide-react";
import { useMemo, useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { createBody, emptyModel, ModelForm, modelValues, patchBody, TestOutcome, type StoredModel } from "@/components/models/model-form";
import { GroupSettingsCard } from "@/components/models/group-settings";
import { PricingCard } from "@/components/models/pricing";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { count } from "@/lib/format";
import { deploymentsHealth, stateOf, type DeploymentHealth } from "@/lib/health";

type Row = {
  key: string;
  group: string;
  provider: string;
  model: string;
  source: "file" | "stored";
  stored?: StoredModel;
  weight: number;
  order: number;
  rpm?: number | null;
  tpm?: number | null;
  tags: string[];
  health?: DeploymentHealth;
};

async function allStored(): Promise<StoredModel[]> {
  const out: StoredModel[] = [];
  let cursor: string | undefined;
  do {
    const page = await data(api.GET("/admin/v1/stored_models", { params: { query: { limit: "200", ...(cursor ? { cursor } : {}) } } }));
    out.push(...page.data);
    cursor = page.has_more ? (page.next_cursor ?? undefined) : undefined;
  } while (cursor);
  return out;
}

function StateBadge({ row }: { row: Row }) {
  if (row.stored?.blocked) return <Badge variant="secondary">Blocked</Badge>;
  if (!row.health) return <Badge variant="secondary">Not checked</Badge>;
  const state = stateOf(row.health);
  const map = {
    healthy: ["Healthy", "success"],
    degraded: ["Recovering", "warning"],
    down: ["Down", "destructive"],
    unchecked: ["Not checked", "secondary"],
  } as const;
  const [label, variant] = map[state];
  return (
    <Badge variant={variant} title={row.health.health?.error ?? undefined}>
      {label}
    </Badge>
  );
}

export default function ModelsPage() {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [search, setSearch] = useState("");
  const [source, setSource] = useState<"all" | "file" | "stored">("all");
  const [adding, setAdding] = useState(false);
  const [editing, setEditing] = useState<StoredModel | null>(null);
  const [tested, setTested] = useState<{ name: string; result: Schemas["TestResult"] } | null>(null);
  const write = can("models:write");

  const routed = useQuery({ queryKey: ["models"], queryFn: () => data(api.GET("/admin/v1/models")) });
  const stored = useQuery({ queryKey: ["stored-models"], queryFn: allStored });
  const health = useQuery({ queryKey: ["deployments-health"], queryFn: deploymentsHealth, refetchInterval: 30_000 });

  const rows: Row[] = useMemo(() => {
    const byId = new Map((health.data ?? []).map((h) => [h.id, h]));
    const file: Row[] = (routed.data?.data ?? [])
      .filter((m) => m.source === "file")
      .map((m) => ({
        key: m.id,
        group: m.model_group,
        provider: m.provider,
        model: m.model,
        source: "file",
        weight: m.weight,
        order: m.order,
        rpm: m.rpm,
        tpm: m.tpm,
        tags: m.tags,
        health: byId.get(m.id),
      }));
    const added: Row[] = (stored.data ?? []).map((m) => ({
      key: m.deployment_id,
      group: m.model_group,
      provider: m.provider,
      model: m.model,
      source: "stored",
      stored: m,
      weight: m.weight,
      order: m.order_index,
      rpm: m.rpm,
      tpm: m.tpm,
      tags: m.tags,
      health: byId.get(m.deployment_id),
    }));
    const q = search.trim().toLowerCase();
    return [...file, ...added]
      .filter((r) => source === "all" || r.source === source)
      .filter((r) => !q || r.group.toLowerCase().includes(q) || r.model.toLowerCase().includes(q) || r.provider.includes(q))
      .sort((a, b) => a.group.localeCompare(b.group) || a.order - b.order);
  }, [routed.data, stored.data, health.data, search, source]);

  const refresh = () => {
    queryClient.invalidateQueries({ queryKey: ["models"] });
    queryClient.invalidateQueries({ queryKey: ["stored-models"] });
    queryClient.invalidateQueries({ queryKey: ["deployments-health"] });
    queryClient.invalidateQueries({ queryKey: ["credentials"] });
  };

  const checkNow = useMutation({
    mutationFn: () => data(api.POST("/admin/v1/deployments/health:check")),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ["deployments-health"] });
      toast.success("Every deployment was checked");
    },
    onError: (e) => toast.error(e instanceof Error ? e.message : "The check failed."),
  });

  async function test(m: StoredModel) {
    try {
      const result = await data(api.POST("/admin/v1/stored_models/{id}:test", { params: { path: { id: m.id } } }));
      setTested({ name: `${m.model_group} · ${m.model}`, result });
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "The test could not run.");
    }
  }

  const error = routed.error ?? stored.error;
  const loading = routed.isPending || stored.isPending;

  return (
    <>
      <PageHeader
        title="Models"
        description="Model groups and the deployments behind them: from the config file, and added here."
        actions={
          <>
            {can("deployments:write") && (
              <Button variant="outline" onClick={() => checkNow.mutate()} disabled={checkNow.isPending}>
                <RefreshCwIcon className={checkNow.isPending ? "animate-spin" : undefined} /> Check health now
              </Button>
            )}
            {write && (
              <Button onClick={() => setAdding(true)}>
                <PlusIcon /> Add a model
              </Button>
            )}
          </>
        }
      />

      <div className="flex flex-wrap items-center gap-3">
        <div className="relative min-w-64 flex-1">
          <SearchIcon className="pointer-events-none absolute top-2.5 left-2.5 size-4 text-muted-foreground" aria-hidden />
          <Input aria-label="Filter by group, model or provider" placeholder="Filter by group, model or provider" className="pl-8" value={search} onChange={(e) => setSearch(e.target.value)} />
        </div>
        <Select value={source} onValueChange={(v) => setSource(v as typeof source)}>
          <SelectTrigger className="w-48" aria-label="Where they come from">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">From anywhere</SelectItem>
            <SelectItem value="file">From the config file</SelectItem>
            <SelectItem value="stored">Added here</SelectItem>
          </SelectContent>
        </Select>
      </div>

      {error ? (
        <ErrorState error={error} retry={refresh} />
      ) : loading ? (
        <Skeleton className="h-72" />
      ) : rows.length === 0 ? (
        <EmptyState title={search || source !== "all" ? "Nothing matches" : "No models yet"} action={write && !search && <Button onClick={() => setAdding(true)}><PlusIcon /> Add a model</Button>}>
          {search || source !== "all" ? "Try another filter." : "Add one here, or in the config file."}
        </EmptyState>
      ) : (
        <div className="rounded-lg border">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Group</TableHead>
                <TableHead>Provider and model</TableHead>
                <TableHead>From</TableHead>
                <TableHead>State</TableHead>
                <TableHead className="text-right">Weight</TableHead>
                <TableHead className="text-right">Order</TableHead>
                <TableHead>Limits</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((r) => (
                <TableRow key={r.key} data-testid={`model-${r.group}-${r.model}`}>
                  <TableCell className="font-medium">{r.group}</TableCell>
                  <TableCell className="max-w-72 truncate">
                    <span className="text-muted-foreground">{r.provider}</span> · <span className="font-mono text-xs">{r.model}</span>
                    {r.tags.length > 0 && <span className="ml-2 text-xs text-muted-foreground">#{r.tags.join(" #")}</span>}
                  </TableCell>
                  <TableCell>
                    <Badge variant="outline">{r.source === "file" ? "Config file" : "Added here"}</Badge>
                  </TableCell>
                  <TableCell>
                    <StateBadge row={r} />
                  </TableCell>
                  <TableCell className="text-right tabular-nums">{r.weight}</TableCell>
                  <TableCell className="text-right tabular-nums">{r.order}</TableCell>
                  <TableCell className="text-muted-foreground">
                    {[r.rpm != null && `${count(r.rpm)} rpm`, r.tpm != null && `${count(r.tpm, { compact: true })} tpm`].filter(Boolean).join(", ") || "None"}
                  </TableCell>
                  <TableCell className="text-right">
                    {r.stored && write && (
                      <DropdownMenu>
                        <DropdownMenuTrigger asChild>
                          <Button variant="ghost" size="icon" aria-label={`Actions for ${r.group} ${r.model}`}>
                            <EllipsisIcon />
                          </Button>
                        </DropdownMenuTrigger>
                        <DropdownMenuContent align="end">
                          <DropdownMenuItem onSelect={() => setEditing(r.stored!)}>
                            <PencilIcon /> Edit
                          </DropdownMenuItem>
                          <DropdownMenuItem onSelect={() => test(r.stored!)}>
                            <PlugZapIcon /> Test the connection
                          </DropdownMenuItem>
                          {r.stored.blocked ? (
                            <DropdownMenuItem
                              onSelect={() =>
                                confirm({
                                  title: `Unblock ${r.group} · ${r.model}?`,
                                  body: "It takes requests again, on every instance at once.",
                                  confirm: "Unblock",
                                  done: "Unblocked",
                                  action: async () => {
                                    await data(api.POST("/admin/v1/stored_models/{id}:unblock", { params: { path: { id: r.stored!.id } } }));
                                    refresh();
                                  },
                                })
                              }
                            >
                              <CircleCheckIcon /> Unblock
                            </DropdownMenuItem>
                          ) : (
                            <DropdownMenuItem
                              onSelect={() =>
                                confirm({
                                  title: `Block ${r.group} · ${r.model}?`,
                                  body: "Its group routes around it until it is unblocked. Its settings stay.",
                                  confirm: "Block",
                                  done: "Blocked",
                                  action: async () => {
                                    await data(api.POST("/admin/v1/stored_models/{id}:block", { params: { path: { id: r.stored!.id } } }));
                                    refresh();
                                  },
                                })
                              }
                            >
                              <BanIcon /> Block
                            </DropdownMenuItem>
                          )}
                          <DropdownMenuSeparator />
                          <DropdownMenuItem
                            variant="destructive"
                            onSelect={() =>
                              confirm({
                                title: `Remove ${r.group} · ${r.model}?`,
                                body: "No more requests go to it. Its usage stays in reports.",
                                confirm: "Remove",
                                destructive: true,
                                done: "Removed",
                                action: async () => {
                                  await data(api.DELETE("/admin/v1/stored_models/{id}", { params: { path: { id: r.stored!.id } } }));
                                  refresh();
                                },
                              })
                            }
                          >
                            <Trash2Icon /> Remove
                          </DropdownMenuItem>
                        </DropdownMenuContent>
                      </DropdownMenu>
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}
      <p className="text-xs text-muted-foreground">Models from the config file are changed there. Those added here reach every instance at once.</p>

      <GroupSettingsCard groups={(stored.data ?? []).map((m) => m.model_group)} />
      <PricingCard />

      <Dialog open={adding} onOpenChange={setAdding}>
        <DialogContent className="sm:max-w-3xl">
          <DialogHeader>
            <DialogTitle>Add a model</DialogTitle>
            <DialogDescription>Every instance routes to it as soon as it is saved.</DialogDescription>
          </DialogHeader>
          <ModelForm
            mode="create"
            initial={emptyModel()}
            submitLabel="Add the model"
            onCancel={() => setAdding(false)}
            onSubmit={async (v) => {
              try {
                await data(api.POST("/admin/v1/stored_models", { body: createBody(v) }));
                toast.success(`Added ${v.model_group}`);
                setAdding(false);
                refresh();
              } catch (e) {
                toast.error(e instanceof Error ? e.message : "Could not add the model.");
              }
            }}
          />
        </DialogContent>
      </Dialog>

      <Dialog open={editing !== null} onOpenChange={(open) => !open && setEditing(null)}>
        {editing && (
          <DialogContent className="sm:max-w-3xl">
            <DialogHeader>
              <DialogTitle>
                Edit {editing.model_group} · {editing.model}
              </DialogTitle>
              <DialogDescription>Only what you change is sent.</DialogDescription>
            </DialogHeader>
            <ModelForm
              mode="edit"
              initial={modelValues(editing)}
              current={editing}
              submitLabel="Save"
              onCancel={() => setEditing(null)}
              onSubmit={async (v) => {
                try {
                  await data(api.PATCH("/admin/v1/stored_models/{id}", { params: { path: { id: editing.id } }, body: patchBody(v, modelValues(editing)) }));
                  toast.success("Saved");
                  setEditing(null);
                  refresh();
                } catch (e) {
                  toast.error(e instanceof Error ? e.message : "Could not save.");
                }
              }}
            />
          </DialogContent>
        )}
      </Dialog>

      <Dialog open={tested !== null} onOpenChange={(open) => !open && setTested(null)}>
        {tested && (
          <DialogContent>
            <DialogHeader>
              <DialogTitle>Testing {tested.name}</DialogTitle>
              <DialogDescription>One small request, as a health check makes.</DialogDescription>
            </DialogHeader>
            <TestOutcome result={tested.result} />
          </DialogContent>
        )}
      </Dialog>
      {dialog}
    </>
  );
}
