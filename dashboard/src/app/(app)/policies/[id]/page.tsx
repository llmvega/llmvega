"use client";

import { keepPreviousData, useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowLeftIcon, LoaderCircleIcon, PencilIcon, PlusIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useParams, useRouter } from "next/navigation";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { Field } from "@/components/forms/field";
import { AttachDialog, type TargetType } from "@/components/guardrails/attach-dialog";
import { targetHref, useTargetNames } from "@/components/guardrails/target-names";
import { bodyOfDraft, draftOf, VersionFields, type VersionDraft } from "@/components/policies/version-fields";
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
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { count, dateTime, relative } from "@/lib/format";
import { describeConditions, sameVersion, type PolicyVersion } from "@/lib/policies";

const STANDALONE = "none";

function List({ items, empty = "—" }: { items: string[]; empty?: string }) {
  return items.length ? <span className="font-mono text-xs">{items.join(", ")}</span> : <span className="text-muted-foreground">{empty}</span>;
}

function NewVersion({ id, base, inherited, onDone }: { id: string; base: PolicyVersion | null; inherited: string[] | null; onDone: () => void }) {
  const [draft, setDraft] = useState<VersionDraft>(draftOf(base));
  const [publish, setPublish] = useState(true);
  const [busy, setBusy] = useState(false);
  const unchanged = base != null && sameVersion(base, { guardrails: draft.guardrails, exempt: draft.exempt, conditions: { models: draft.models, tags: draft.tags, call_types: draft.call_types } });
  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={async (e) => {
        e.preventDefault();
        setBusy(true);
        try {
          const v = await data(api.POST("/admin/v1/policies/{id}/versions", { params: { path: { id } }, body: { ...bodyOfDraft(draft), publish } }));
          toast.success(publish ? `Version ${v.version} is live` : `Version ${v.version} saved, not live`);
          onDone();
        } catch (err) {
          toast.error(err instanceof Error ? err.message : "Could not save it.");
        } finally {
          setBusy(false);
        }
      }}
    >
      <VersionFields draft={draft} onChange={setDraft} inherited={inherited} />
      <div className="flex items-center gap-2">
        <Checkbox id="nv-publish" checked={publish} onCheckedChange={(v) => setPublish(v === true)} />
        <Label htmlFor="nv-publish" className="font-normal">
          Make it live now
        </Label>
      </div>
      {unchanged && <p className="text-xs text-muted-foreground">It holds the same as the version it starts from.</p>}
      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />} Save the version
        </Button>
      </div>
    </form>
  );
}

export default function PolicyPage() {
  const { id } = useParams<{ id: string }>();
  const router = useRouter();
  const queryClient = useQueryClient();
  const { can, canAt } = useSession();
  const { confirm, dialog } = useConfirm();
  const [versioning, setVersioning] = useState(false);
  const [editing, setEditing] = useState(false);
  const [attaching, setAttaching] = useState(false);
  const [compare, setCompare] = useState<{ from?: number; to?: number }>({});
  const [days, setDays] = useState("7");
  const [estimate, setEstimate] = useState<number | null>(null);
  const [description, setDescription] = useState("");
  const [parent, setParent] = useState(STANDALONE);

  const policy = useQuery({ queryKey: ["policy", id], queryFn: () => data(api.GET("/admin/v1/policies/{id}", { params: { path: { id } } })) });
  const all = useQuery({ queryKey: ["policies"], queryFn: () => data(api.GET("/admin/v1/policies")) });
  const versions = useQuery({ queryKey: ["policy-versions", id], queryFn: () => data(api.GET("/admin/v1/policies/{id}/versions", { params: { path: { id } } })) });
  const attachments = useQuery({ queryKey: ["policy-attachments"], queryFn: () => data(api.GET("/admin/v1/policy_attachments")) });
  const p = policy.data;
  const mine = (attachments.data?.data ?? []).filter((a) => a.policy_id === id);
  const names = useTargetNames(mine);
  const admin = canAt("guardrails:write", { type: "instance" });
  const list = versions.data?.data ?? [];
  const from = compare.from ?? list[1]?.version;
  const to = compare.to ?? list[0]?.version;
  const comparison = useQuery({
    queryKey: ["policy-compare", id, from, to],
    queryFn: () => data(api.GET("/admin/v1/policies/{id}/compare", { params: { path: { id }, query: { from: String(from), to: String(to) } } })),
    enabled: from != null && to != null && from !== to,
  });
  const readsRequests = canAt("requests:read", { type: "instance" }) && canAt("guardrails:read", { type: "instance" });
  const impact = useQuery({
    queryKey: ["policy-impact", id, days, estimate ?? p?.live_version],
    queryFn: () =>
      data(api.GET("/admin/v1/policies/{id}/impact", { params: { path: { id }, query: { days, ...(estimate != null ? { version: String(estimate) } : {}) } } })),
    enabled: readsRequests && !!p,
    placeholderData: keepPreviousData,
  });

  const refresh = () =>
    Promise.all(["policy", "policies", "policy-versions", "policy-impact"].map((k) => queryClient.invalidateQueries({ queryKey: k === "policies" ? [k] : [k, id] })));

  const back = (
    <Link href="/policies" className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
      <ArrowLeftIcon className="size-4" /> Policies
    </Link>
  );
  if (policy.error)
    return (
      <>
        {back}
        <ErrorState error={policy.error} retry={() => policy.refetch()} />
      </>
    );
  if (!p)
    return (
      <>
        {back}
        <Skeleton className="h-80" />
      </>
    );

  const others = (all.data?.data ?? []).filter((x) => x.id !== id);
  const parentPolicy = others.find((x) => x.id === p.parent_id);
  const inherited = p.parent_id ? (parentPolicy?.guardrails ?? []) : null;
  const latest = list[0] ?? null;
  const types: TargetType[] = admin ? ["instance", "key", "team", "project", "organization", "model", "tag"] : ["key", "team", "project", "organization"];

  const makeLive = (v: number) =>
    confirm({
      title: p.live_version != null && v < p.live_version ? `Roll back to version ${v}?` : `Make version ${v} live?`,
      body: "It applies wherever the policy is attached, on every instance, from the next request.",
      confirm: p.live_version != null && v < p.live_version ? "Roll back" : "Make it live",
      done: `Version ${v} is live`,
      action: async () => {
        await data(api.PUT("/admin/v1/policies/{id}/live_version", { params: { path: { id } }, body: { version: v } }));
        await refresh();
      },
    });

  return (
    <>
      {back}
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="space-y-1">
          <h1 className="font-mono text-2xl font-semibold tracking-tight">{p.name}</h1>
          {p.description && <p className="text-sm text-muted-foreground">{p.description}</p>}
          <div className="flex flex-wrap items-center gap-2 text-sm">
            {p.live_version != null ? <Badge variant="secondary">Version {p.live_version} live</Badge> : <Badge variant="outline">None live</Badge>}
            {parentPolicy && (
              <span className="text-muted-foreground">
                Builds on{" "}
                <Link href={`/policies/${parentPolicy.id}`} className="underline underline-offset-4">
                  {parentPolicy.name}
                </Link>
              </span>
            )}
          </div>
        </div>
        {admin && (
          <div className="flex flex-wrap gap-2">
            <Button onClick={() => setVersioning(true)}>
              <PlusIcon /> New version
            </Button>
            <Button
              variant="outline"
              onClick={() => {
                setDescription(p.description ?? "");
                setParent(p.parent_id ?? STANDALONE);
                setEditing(true);
              }}
            >
              <PencilIcon /> Edit
            </Button>
            <Button
              variant="outline"
              onClick={() =>
                confirm({
                  title: `Remove ${p.name}?`,
                  body: "Its versions and attachments go with it, and its guardrails stop applying through it at once. A policy others build on cannot be removed.",
                  confirm: "Remove",
                  destructive: true,
                  done: "Removed",
                  action: async () => {
                    await data(api.DELETE("/admin/v1/policies/{id}", { params: { path: { id } } }));
                    await queryClient.invalidateQueries({ queryKey: ["policies"] });
                    router.push("/policies");
                  },
                })
              }
            >
              <Trash2Icon /> Remove
            </Button>
          </div>
        )}
      </div>

      <Card>
        <CardHeader>
          <CardTitle>What it applies</CardTitle>
          <CardDescription>The live version with what it inherits.</CardDescription>
        </CardHeader>
        <CardContent>
          <dl className="grid grid-cols-[minmax(10rem,auto)_1fr] gap-x-6 gap-y-2 text-sm">
            <dt className="text-muted-foreground">Guardrails</dt>
            <dd data-testid="applies">
              <List items={p.guardrails} empty="None" />
            </dd>
            <dt className="text-muted-foreground">To</dt>
            <dd>{describeConditions(p.conditions)}, where it is attached</dd>
            {p.live && (
              <>
                <dt className="text-muted-foreground">Its own</dt>
                <dd>
                  <List items={p.live.guardrails} empty="None: only what it inherits" />
                </dd>
                {p.parent_id && (
                  <>
                    <dt className="text-muted-foreground">Leaves out</dt>
                    <dd>
                      <List items={p.live.exempt} empty="Nothing it inherits" />
                    </dd>
                  </>
                )}
              </>
            )}
          </dl>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Versions</CardTitle>
          <CardDescription>Each save is a version that never changes. Any one can be made live: a newer one to publish it, an older one to roll back.</CardDescription>
        </CardHeader>
        <CardContent className="grid gap-6">
          {versions.isPending ? (
            <Skeleton className="h-32" />
          ) : (
            <Table aria-label="Versions">
              <TableHeader>
                <TableRow>
                  <TableHead>Version</TableHead>
                  <TableHead>Guardrails</TableHead>
                  <TableHead>Applies to</TableHead>
                  <TableHead>Note</TableHead>
                  <TableHead>Made</TableHead>
                  <TableHead>
                    <span className="sr-only">Actions</span>
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {list.map((v) => (
                  <TableRow key={v.version} data-testid={`version-${v.version}`}>
                    <TableCell>
                      {v.version} {v.version === p.live_version && <Badge variant="secondary">Live</Badge>}
                    </TableCell>
                    <TableCell>
                      <List items={v.guardrails} />
                      {v.exempt.length > 0 && <div className="text-xs text-muted-foreground">Leaves out {v.exempt.join(", ")}</div>}
                    </TableCell>
                    <TableCell className="text-muted-foreground">{describeConditions(v.conditions)}</TableCell>
                    <TableCell className="max-w-64 text-muted-foreground">{v.note ?? "—"}</TableCell>
                    <TableCell className="text-muted-foreground" title={dateTime(v.created_at)}>
                      {relative(v.created_at)}
                    </TableCell>
                    <TableCell className="text-right">
                      {admin && v.version !== p.live_version && (
                        <Button variant="outline" size="sm" onClick={() => makeLive(v.version)}>
                          {p.live_version != null && v.version < p.live_version ? "Roll back to this" : "Make live"}
                        </Button>
                      )}
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          )}
          {list.length > 1 && (
            <div className="grid gap-3">
              <div className="flex flex-wrap items-end gap-3">
                <Field id="c-from" label="Compare">
                  <Select value={String(from)} onValueChange={(v) => setCompare((c) => ({ ...c, from: Number(v) }))}>
                    <SelectTrigger id="c-from" className="w-36">
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {list.map((v) => (
                        <SelectItem key={v.version} value={String(v.version)}>
                          Version {v.version}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </Field>
                <Field id="c-to" label="with">
                  <Select value={String(to)} onValueChange={(v) => setCompare((c) => ({ ...c, to: Number(v) }))}>
                    <SelectTrigger id="c-to" className="w-36">
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {list.map((v) => (
                        <SelectItem key={v.version} value={String(v.version)}>
                          Version {v.version}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </Field>
              </div>
              {from === to ? (
                <p className="text-sm text-muted-foreground">Choose two different versions.</p>
              ) : comparison.data ? (
                <ul className="grid gap-1 text-sm" aria-label="Differences" data-testid="differences">
                  {comparison.data.guardrails_added.length > 0 && <li>Adds {comparison.data.guardrails_added.join(", ")}</li>}
                  {comparison.data.guardrails_removed.length > 0 && <li>No longer has {comparison.data.guardrails_removed.join(", ")}</li>}
                  {comparison.data.exempt_added.length > 0 && <li>Now leaves out {comparison.data.exempt_added.join(", ")}</li>}
                  {comparison.data.exempt_removed.length > 0 && <li>No longer leaves out {comparison.data.exempt_removed.join(", ")}</li>}
                  {comparison.data.conditions.map((c) => (
                    <li key={c.field}>
                      {c.field === "models" ? "Models" : c.field === "tags" ? "Tags" : "Kinds of call"}: {c.added.length > 0 && `adds ${c.added.join(", ")}`}
                      {c.added.length > 0 && c.removed.length > 0 && "; "}
                      {c.removed.length > 0 && `drops ${c.removed.join(", ")}`}
                    </li>
                  ))}
                  {comparison.data.guardrails_added.length +
                    comparison.data.guardrails_removed.length +
                    comparison.data.exempt_added.length +
                    comparison.data.exempt_removed.length +
                    comparison.data.conditions.length ===
                    0 && <li className="text-muted-foreground">They hold the same.</li>}
                </ul>
              ) : comparison.isPending ? (
                <Skeleton className="h-12" />
              ) : null}
            </div>
          )}
        </CardContent>
      </Card>

      {readsRequests && (
        <Card>
          <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-4">
            <div className="grid gap-1.5">
              <CardTitle>What it would reach</CardTitle>
              <CardDescription>Recorded requests through its attachments that meet its conditions: how many would have gone through its guardrails.</CardDescription>
            </div>
            <div className="flex flex-wrap gap-2">
              <Select value={String(estimate ?? p.live_version ?? "")} onValueChange={(v) => setEstimate(Number(v))}>
                <SelectTrigger className="w-40" aria-label="Version to estimate">
                  <SelectValue placeholder="Version" />
                </SelectTrigger>
                <SelectContent>
                  {list.map((v) => (
                    <SelectItem key={v.version} value={String(v.version)}>
                      Version {v.version}
                      {v.version === p.live_version ? " (live)" : ""}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
              <Select value={days} onValueChange={setDays}>
                <SelectTrigger className="w-40" aria-label="Over">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="1">The last day</SelectItem>
                  <SelectItem value="7">The last 7 days</SelectItem>
                  <SelectItem value="31">The last 31 days</SelectItem>
                </SelectContent>
              </Select>
            </div>
          </CardHeader>
          <CardContent>
            {impact.error ? (
              <ErrorState error={impact.error} retry={() => impact.refetch()} />
            ) : !impact.data ? (
              <Skeleton className="h-12" />
            ) : (
              <p className="text-sm" data-testid="impact">
                <strong>{count(impact.data.requests)}</strong> {impact.data.requests === 1 ? "request" : "requests"} from {count(impact.data.keys)} {impact.data.keys === 1 ? "key" : "keys"} in {count(impact.data.teams)}{" "}
                {impact.data.teams === 1 ? "team" : "teams"}
                {impact.data.guardrails.length > 0 ? `, each through ${impact.data.guardrails.join(", ")}` : ", though it applies no guardrails"}.
                {mine.length === 0 && " It is not attached anywhere yet."}
              </p>
            )}
          </CardContent>
        </Card>
      )}

      <Card>
        <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-4">
          <div className="grid gap-1.5">
            <CardTitle>Attached to</CardTitle>
            <CardDescription>It applies to requests through these, under its conditions.</CardDescription>
          </div>
          {can("guardrails:write") && (
            <Button variant="outline" onClick={() => setAttaching(true)}>
              <PlusIcon /> Attach
            </Button>
          )}
        </CardHeader>
        <CardContent>
          {mine.length === 0 ? (
            <p className="text-sm text-muted-foreground">Not attached to anything you may see.</p>
          ) : (
            <Table aria-label="Attached to">
              <TableHeader>
                <TableRow>
                  <TableHead>What</TableHead>
                  <TableHead>When</TableHead>
                  <TableHead>
                    <span className="sr-only">Actions</span>
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {mine.map((a) => {
                  const href = targetHref(a.target_type, a.target_id);
                  const label = names.label(a.target_type, a.target_id);
                  return (
                    <TableRow key={a.id}>
                      <TableCell>
                        {href ? (
                          <Link href={href} className="underline-offset-4 hover:underline">
                            {label}
                          </Link>
                        ) : (
                          label
                        )}
                      </TableCell>
                      <TableCell className="text-muted-foreground">{relative(a.created_at)}</TableCell>
                      <TableCell className="text-right">
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Detach from ${label}`}
                          onClick={() =>
                            confirm({
                              title: `Detach from ${label}?`,
                              body: "Its guardrails stop applying there through this policy from the next request.",
                              confirm: "Detach",
                              destructive: true,
                              done: "Detached",
                              action: async () => {
                                await data(api.DELETE("/admin/v1/policy_attachments/{id}", { params: { path: { id: a.id } } }));
                                await queryClient.invalidateQueries({ queryKey: ["policy-attachments"] });
                                await refresh();
                              },
                            })
                          }
                        >
                          <Trash2Icon />
                        </Button>
                      </TableCell>
                    </TableRow>
                  );
                })}
              </TableBody>
            </Table>
          )}
        </CardContent>
      </Card>

      <Dialog open={versioning} onOpenChange={setVersioning}>
        <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-2xl">
          <DialogHeader>
            <DialogTitle>New version</DialogTitle>
            <DialogDescription>It starts from version {latest?.version ?? 1}. The versions before it stay as they are.</DialogDescription>
          </DialogHeader>
          {versioning && (
            <NewVersion
              id={id}
              base={latest}
              inherited={inherited}
              onDone={async () => {
                setVersioning(false);
                await refresh();
              }}
            />
          )}
        </DialogContent>
      </Dialog>

      <Dialog open={editing} onOpenChange={setEditing}>
        <DialogContent className="sm:max-w-lg">
          <DialogHeader>
            <DialogTitle>Edit {p.name}</DialogTitle>
            <DialogDescription>What it is for, and what it builds on. Its guardrails change with a new version.</DialogDescription>
          </DialogHeader>
          <form
            className="grid gap-4"
            onSubmit={async (e) => {
              e.preventDefault();
              try {
                await data(
                  api.PATCH("/admin/v1/policies/{id}", {
                    params: { path: { id } },
                    body: { description: description.trim() || null, parent_id: parent === STANDALONE ? null : parent },
                  }),
                );
                toast.success("Saved");
                setEditing(false);
                await refresh();
              } catch (err) {
                toast.error(err instanceof Error ? err.message : "Could not save it.");
              }
            }}
          >
            <Field id="e-description" label="What it is for">
              <Input id="e-description" value={description} onChange={(e) => setDescription(e.target.value)} />
            </Field>
            <Field id="e-parent" label="Builds on" hint="Changing it changes what this policy applies, at once.">
              <Select value={parent} onValueChange={setParent}>
                <SelectTrigger id="e-parent" aria-describedby="e-parent-hint">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value={STANDALONE}>Nothing: it stands alone</SelectItem>
                  {others.map((o) => (
                    <SelectItem key={o.id} value={o.id}>
                      {o.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Field>
            <div className="flex justify-end">
              <Button type="submit">Save</Button>
            </div>
          </form>
        </DialogContent>
      </Dialog>

      <AttachDialog
        open={attaching}
        onOpenChange={setAttaching}
        title={`Attach ${p.name}`}
        description="Its guardrails apply to requests through what you choose, under its conditions, from the next request."
        types={types}
        attach={async (target_type, target_id) => {
          await data(api.POST("/admin/v1/policy_attachments", { body: { policy_id: id, target_type, target_id } }));
          await queryClient.invalidateQueries({ queryKey: ["policy-attachments"] });
          await refresh();
        }}
      />
      {dialog}
    </>
  );
}
