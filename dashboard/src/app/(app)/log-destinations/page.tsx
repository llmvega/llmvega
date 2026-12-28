"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PencilIcon, PlusIcon, SendIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { EntityPicker, type Entity } from "@/components/entity-picker";
import { targetHref, useTargetNames } from "@/components/guardrails/target-names";
import { DestinationFormBody } from "@/components/logging/destination-form";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession, type Scope } from "@/lib/api/session";
import { count, relative } from "@/lib/format";
import { describeTarget, describeTest, health, KIND_LABEL, type Destination, type TestResult } from "@/lib/logging";

const TONE: Record<string, "secondary" | "outline" | "destructive"> = { ok: "secondary", warn: "outline", bad: "destructive", off: "outline" };

function scopeOf(d: Destination): Scope {
  if (d.owner_type === "organization") return { type: "organization", id: d.owner_id! };
  if (d.owner_type === "team") return { type: "team", id: d.owner_id! };
  return { type: "instance" };
}

export default function LogDestinationsPage() {
  const { can, canAt } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [editing, setEditing] = useState<Destination | "new" | null>(null);
  const [tests, setTests] = useState<Record<string, string>>({});
  const [testing, setTesting] = useState<string | null>(null);
  const list = useQuery({
    queryKey: ["log-destinations"],
    queryFn: async () => (await data(api.GET("/admin/v1/log_destinations"))) as unknown as { data: Destination[] },
  });
  const destinations = list.data?.data ?? [];
  const names = useTargetNames(destinations.map((d) => ({ target_type: d.owner_type, target_id: d.owner_id })));
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["log-destinations"] });

  async function test(d: Destination) {
    setTesting(d.id);
    try {
      const r = (await data(api.POST("/admin/v1/log_destinations/{id}/test", { params: { path: { id: d.id } } }))) as unknown as TestResult;
      setTests((t) => ({ ...t, [d.id]: describeTest(r) }));
    } catch (e) {
      setTests((t) => ({ ...t, [d.id]: e instanceof Error ? e.message : "Could not test it" }));
    } finally {
      setTesting(null);
      void refresh();
    }
  }

  return (
    <>
      <PageHeader
        title="Log destinations"
        description="Where each finished request is sent once it is on the record: for every request, or an organization's or a team's own. Failed batches are tried again."
        actions={
          can("logs:write") && (
            <Button onClick={() => setEditing("new")}>
              <PlusIcon /> Add a destination
            </Button>
          )
        }
      />
      {list.error ? (
        <ErrorState error={list.error} retry={() => list.refetch()} />
      ) : list.isPending ? (
        <Skeleton className="h-48" />
      ) : destinations.length === 0 ? (
        <EmptyState
          title="No log destinations"
          action={
            can("logs:write") && (
              <Button onClick={() => setEditing("new")}>
                <PlusIcon /> Add a destination
              </Button>
            )
          }
        >
          Requests stay in the request log only. Add a webhook, an OpenTelemetry collector, an S3 bucket or an Azure container to send them on.
        </EmptyState>
      ) : (
        <div className="rounded-lg border">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>Sends to</TableHead>
                <TableHead>For</TableHead>
                <TableHead>State</TableHead>
                <TableHead className="text-right">Delivered</TableHead>
                <TableHead className="text-right">Waiting</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {destinations.map((d) => {
                const h = health(d);
                const writable = canAt("logs:write", scopeOf(d));
                const href = targetHref(d.owner_type, d.owner_id ?? "");
                const owner = names.label(d.owner_type, d.owner_id ?? "");
                return (
                  <TableRow key={d.id} data-testid={`destination-${d.name}`}>
                    <TableCell className="align-top">
                      <div className="font-mono font-medium">{d.name}</div>
                      <div className="text-xs text-muted-foreground">{KIND_LABEL[d.kind] ?? d.kind}</div>
                      {tests[d.id] && (
                        <p className="mt-1 max-w-80 text-xs" role="status" data-testid={`test-${d.name}`}>
                          {tests[d.id]}
                        </p>
                      )}
                    </TableCell>
                    <TableCell className="max-w-72 truncate align-top font-mono text-xs text-muted-foreground" title={describeTarget(d)}>
                      {describeTarget(d)}
                    </TableCell>
                    <TableCell className="align-top">
                      {href ? (
                        <Link href={href} className="underline-offset-4 hover:underline">
                          {owner}
                        </Link>
                      ) : (
                        owner
                      )}
                    </TableCell>
                    <TableCell className="align-top">
                      <div className="flex flex-wrap gap-1">
                        <Badge variant={TONE[h.tone]}>{h.label}</Badge>
                        {d.source === "file" && <Badge variant="outline">Configuration file</Badge>}
                      </div>
                      {d.status.last_error && <p className="mt-1 max-w-64 text-xs text-destructive">{d.status.last_error}</p>}
                      {d.status.last_delivered_at && <p className="mt-1 text-xs text-muted-foreground">Last sent {relative(d.status.last_delivered_at)}</p>}
                    </TableCell>
                    <TableCell className="text-right align-top">
                      {count(d.status.delivered)}
                      {d.status.dead_lettered > 0 && <div className="text-xs text-destructive">{count(d.status.dead_lettered)} given up</div>}
                      {d.status.dropped > 0 && <div className="text-xs text-destructive">{count(d.status.dropped)} dropped</div>}
                    </TableCell>
                    <TableCell className="text-right align-top">{d.status.backlog == null ? "—" : count(d.status.backlog)}</TableCell>
                    <TableCell className="text-right align-top">
                      {writable && (
                        <div className="flex justify-end gap-1">
                          <Button variant="ghost" size="icon" aria-label={`Test ${d.name}`} disabled={testing === d.id} onClick={() => test(d)}>
                            {testing === d.id ? <LoaderCircleIcon className="animate-spin" /> : <SendIcon />}
                          </Button>
                          {d.source === "runtime" && (
                            <>
                              <Button variant="ghost" size="icon" aria-label={`Edit ${d.name}`} onClick={() => setEditing(d)}>
                                <PencilIcon />
                              </Button>
                              <Button
                                variant="ghost"
                                size="icon"
                                aria-label={`Remove ${d.name}`}
                                onClick={() =>
                                  confirm({
                                    title: `Remove ${d.name}?`,
                                    body: "Requests stop being sent to it, and what was waiting to be sent is dropped.",
                                    confirm: "Remove",
                                    destructive: true,
                                    done: "Destination removed",
                                    action: async () => {
                                      await data(api.DELETE("/admin/v1/log_destinations/{id}", { params: { path: { id: d.id } } }));
                                      await refresh();
                                    },
                                  })
                                }
                              >
                                <Trash2Icon />
                              </Button>
                            </>
                          )}
                        </div>
                      )}
                    </TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
          <p className="border-t px-4 py-2 text-xs text-muted-foreground">Counts are this instance&apos;s since it started; what is waiting is everyone&apos;s.</p>
        </div>
      )}

      {canAt("logs:read", { type: "instance" }) && <Exclusions />}
      <KeyDestinations />

      <Dialog open={editing !== null} onOpenChange={(open) => !open && setEditing(null)}>
        <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-2xl">
          <DialogHeader>
            <DialogTitle>{editing === "new" ? "Add a log destination" : `Edit ${editing?.name ?? ""}`}</DialogTitle>
            <DialogDescription>It is checked before it is saved, and used on every instance from then on.</DialogDescription>
          </DialogHeader>
          {editing !== null && (
            <DestinationFormBody
              view={editing === "new" ? undefined : editing}
              onSaved={() => {
                setEditing(null);
                void refresh();
              }}
            />
          )}
        </DialogContent>
      </Dialog>
      {dialog}
    </>
  );
}

/** Keys and teams whose requests are sent nowhere. */
function Exclusions() {
  const { canAt } = useSession();
  const queryClient = useQueryClient();
  const [picked, setPicked] = useState<Entity | null>(null);
  const [busy, setBusy] = useState(false);
  const writable = canAt("logs:write", { type: "instance" });
  const list = useQuery({
    queryKey: ["log-exclusions"],
    queryFn: async () => (await data(api.GET("/admin/v1/log_exclusions"))) as unknown as { keys: string[]; teams: string[] },
  });
  const rows = [...(list.data?.keys ?? []).map((id) => ({ target_type: "key", target_id: id })), ...(list.data?.teams ?? []).map((id) => ({ target_type: "team", target_id: id }))];
  const names = useTargetNames(rows);

  async function set(kind: string, id: string, excluded: boolean) {
    setBusy(true);
    try {
      const path = { params: { path: { kind, id } } };
      await data(excluded ? api.PUT("/admin/v1/log_exclusions/{kind}/{id}", path) : api.DELETE("/admin/v1/log_exclusions/{kind}/{id}", path));
      toast.success(excluded ? "Left out of every export" : "Exported again");
      setPicked(null);
      await queryClient.invalidateQueries({ queryKey: ["log-exclusions"] });
      await queryClient.invalidateQueries({ queryKey: ["key-log-destinations"] });
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not change it");
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card id="left-out">
      <CardHeader>
        <CardTitle>Left out</CardTitle>
        <CardDescription>Keys and teams whose requests are sent to no destination at all. They stay in the request log.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4">
        {list.error ? (
          <ErrorState error={list.error} retry={() => list.refetch()} />
        ) : rows.length === 0 ? (
          <p className="text-sm text-muted-foreground">Every key&apos;s and team&apos;s requests are exported.</p>
        ) : (
          <ul className="grid gap-2" aria-label="Left out of exports">
            {rows.map((r) => (
              <li key={`${r.target_type}-${r.target_id}`} className="flex items-center justify-between gap-2 rounded-md border px-3 py-2 text-sm">
                <span>{names.label(r.target_type, r.target_id)}</span>
                {writable && (
                  <Button variant="outline" size="sm" disabled={busy} onClick={() => set(r.target_type, r.target_id, false)}>
                    Export again
                  </Button>
                )}
              </li>
            ))}
          </ul>
        )}
        {writable && (
          <div className="flex flex-wrap items-end gap-3">
            <div className="min-w-72 flex-1">
              <EntityPicker value={picked} onChange={setPicked} types={["key", "team"]} idPrefix="x" />
            </div>
            <Button variant="outline" disabled={!picked || busy} onClick={() => picked && set(picked.entity_type, picked.entity_id, true)}>
              Leave out
            </Button>
          </div>
        )}
      </CardContent>
    </Card>
  );
}

interface KeyView {
  key_id: string;
  excluded: boolean;
  destinations: { id: string; name: string; kind: string }[];
  tests?: { id: string; result: TestResult | { skipped: string } }[];
}

/** Which destinations one key's requests reach, and a test of each. */
function KeyDestinations() {
  const { can } = useSession();
  const [picked, setPicked] = useState<Entity | null>(null);
  const [tested, setTested] = useState<KeyView | null>(null);
  const [busy, setBusy] = useState(false);
  const id = picked?.entity_id;
  const view = useQuery({
    queryKey: ["key-log-destinations", id],
    queryFn: async () => (await data(api.GET("/admin/v1/keys/{id}/log_destinations", { params: { path: { id: id! } } }))) as unknown as KeyView,
    enabled: !!id,
  });
  const results = tested?.key_id === id ? tested : null;

  async function test() {
    if (!id) return;
    setBusy(true);
    try {
      setTested((await data(api.POST("/admin/v1/keys/{id}/log_destinations/test", { params: { path: { id } } }))) as unknown as KeyView);
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not test them");
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card id="key-reach">
      <CardHeader>
        <CardTitle>Where a key&apos;s requests go</CardTitle>
        <CardDescription>Of the destinations you may see. A test sends each a made-up request, marked test.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4">
        <div className="max-w-md">
          <EntityPicker value={picked} onChange={setPicked} types={["key"]} hideType idPrefix="k" />
        </div>
        {view.error ? (
          <ErrorState error={view.error} retry={() => view.refetch()} />
        ) : view.data ? (
          view.data.excluded ? (
            <p className="text-sm">This key&apos;s requests are left out of every export.</p>
          ) : view.data.destinations.length === 0 ? (
            <p className="text-sm text-muted-foreground">They reach no destination you may see.</p>
          ) : (
            <>
              <ul className="grid gap-2" aria-label="Destinations this key reaches">
                {view.data.destinations.map((d) => {
                  const result = results?.tests?.find((t) => t.id === d.id)?.result;
                  return (
                    <li key={d.id} className="rounded-md border px-3 py-2 text-sm">
                      <span className="font-mono">{d.name}</span> <span className="text-muted-foreground">({KIND_LABEL[d.kind] ?? d.kind})</span>
                      {result && <p className="text-xs">{describeTest(result)}</p>}
                    </li>
                  );
                })}
              </ul>
              {can("logs:write") && (
                <Button variant="outline" className="justify-self-start" disabled={busy} onClick={test}>
                  {busy ? <LoaderCircleIcon className="animate-spin" /> : <SendIcon />} Test them
                </Button>
              )}
            </>
          )
        ) : null}
      </CardContent>
    </Card>
  );
}
