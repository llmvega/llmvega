"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PlusIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { Field } from "@/components/forms/field";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { useNames } from "@/lib/entities";

interface CachePolicy {
  scope_type: "team" | "project";
  scope_id: string;
  enabled?: boolean | null;
  mode?: "default_on" | "default_off" | null;
  ttl_secs?: number | null;
}

const KEEP = "keep";

function describe(p: CachePolicy): string {
  const parts = [
    p.enabled === false ? "Not cached" : p.enabled === true ? "Cached" : null,
    p.mode === "default_off" ? "only requests that ask" : p.mode === "default_on" ? "every request unless it asks not" : null,
    p.ttl_secs != null ? `kept ${p.ttl_secs.toLocaleString()} seconds` : null,
  ].filter(Boolean);
  return parts.length ? parts.join(", ") : "As further out";
}

/** What a team or a project does differently with the cache: a project's over its team's, over the model's, over the gateway's. */
export function CachePolicies() {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [editing, setEditing] = useState<CachePolicy | "new" | null>(null);
  const policies = useQuery({
    queryKey: ["cache-policies"],
    queryFn: async () => (await data(api.GET("/admin/v1/cache/policies"))) as unknown as { data: CachePolicy[] },
  });
  const rows = policies.data?.data ?? [];
  const teamNames = useNames("team", rows.filter((r) => r.scope_type === "team").map((r) => r.scope_id));
  const projectNames = useNames("project", rows.filter((r) => r.scope_type === "project").map((r) => r.scope_id));
  const name = (p: CachePolicy) => (p.scope_type === "team" ? `Team ${teamNames(p.scope_id)}` : `Project ${projectNames(p.scope_id)}`);
  const write = can("cache:write");

  return (
    <Card>
      <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-4">
        <div className="grid gap-1.5">
          <CardTitle>For teams and projects</CardTitle>
          <CardDescription>A project&apos;s settings come before its team&apos;s, a team&apos;s before the model&apos;s, and a model&apos;s before the gateway&apos;s. What is left unset comes from further out.</CardDescription>
        </div>
        {write && (
          <Button variant="outline" onClick={() => setEditing("new")}>
            <PlusIcon /> Set for a team or project
          </Button>
        )}
      </CardHeader>
      <CardContent>
        {rows.length === 0 ? (
          <p className="text-sm text-muted-foreground">Every team and project you may see caches as the gateway does.</p>
        ) : (
          <Table aria-label="Cache settings for teams and projects">
            <TableHeader>
              <TableRow>
                <TableHead>For</TableHead>
                <TableHead>What it does</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((p) => (
                <TableRow key={`${p.scope_type}-${p.scope_id}`}>
                  <TableCell>
                    {p.scope_type === "team" ? (
                      <Link href={`/teams/${p.scope_id}`} className="underline-offset-4 hover:underline">
                        {name(p)}
                      </Link>
                    ) : (
                      name(p)
                    )}
                  </TableCell>
                  <TableCell>{describe(p)}</TableCell>
                  <TableCell className="text-right">
                    {write && (
                      <div className="flex justify-end gap-1">
                        <Button variant="ghost" size="sm" onClick={() => setEditing(p)}>
                          Change
                        </Button>
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Remove the settings for ${name(p)}`}
                          onClick={() =>
                            confirm({
                              title: `Remove the settings for ${name(p)}?`,
                              body: "It caches as further out from the next request.",
                              confirm: "Remove",
                              destructive: true,
                              done: "Removed",
                              action: async () => {
                                await data(api.DELETE("/admin/v1/cache/policies/{scope_type}/{scope_id}", { params: { path: { scope_type: p.scope_type, scope_id: p.scope_id } } }));
                                await queryClient.invalidateQueries({ queryKey: ["cache-policies"] });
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
        )}
      </CardContent>
      <Dialog open={editing !== null} onOpenChange={(o) => !o && setEditing(null)}>
        <DialogContent className="sm:max-w-lg">
          <DialogHeader>
            <DialogTitle>{editing === "new" ? "Set for a team or project" : editing ? `Change the settings for ${name(editing)}` : ""}</DialogTitle>
            <DialogDescription>A team&apos;s settings are set by those who look after the team from outside it, such as its organization; a project&apos;s by its team.</DialogDescription>
          </DialogHeader>
          {editing && (
            <PolicyForm
              current={editing === "new" ? null : editing}
              onDone={async () => {
                setEditing(null);
                await queryClient.invalidateQueries({ queryKey: ["cache-policies"] });
              }}
            />
          )}
        </DialogContent>
      </Dialog>
      {dialog}
    </Card>
  );
}

function PolicyForm({ current, onDone }: { current: CachePolicy | null; onDone: () => void }) {
  const { can } = useSession();
  const [scope, setScope] = useState<"team" | "project">(current?.scope_type ?? "team");
  const [id, setId] = useState(current?.scope_id ?? "");
  const [enabled, setEnabled] = useState(current?.enabled == null ? KEEP : String(current.enabled));
  const [mode, setMode] = useState(current?.mode ?? KEEP);
  const [ttl, setTtl] = useState(current?.ttl_secs != null ? String(current.ttl_secs) : "");
  const [busy, setBusy] = useState(false);
  const teams = useQuery({
    queryKey: ["teams", "all"],
    queryFn: () => data(api.GET("/admin/v1/teams", { params: { query: { limit: "200" } } })),
    enabled: !current && scope === "team" && can("teams:read"),
  });
  const projects = useQuery({
    queryKey: ["projects", "all"],
    queryFn: () => data(api.GET("/admin/v1/projects", { params: { query: { limit: "200" } } })),
    enabled: !current && scope === "project" && can("projects:read"),
  });
  const options = (scope === "team" ? teams.data?.data : projects.data?.data) ?? [];
  const ttlError = ttl !== "" && !/^\d+$/.test(ttl) ? "Seconds, a whole number." : undefined;

  return (
    <form
      className="grid gap-4"
      onSubmit={async (e) => {
        e.preventDefault();
        if (!id || ttlError) return;
        setBusy(true);
        try {
          await data(
            api.PUT("/admin/v1/cache/policies/{scope_type}/{scope_id}", {
              params: { path: { scope_type: scope, scope_id: id } },
              body: {
                ...(enabled !== KEEP ? { enabled: enabled === "true" } : {}),
                ...(mode !== KEEP ? { mode } : {}),
                ...(ttl ? { ttl_secs: Number(ttl) } : {}),
              },
            }),
          );
          toast.success("Saved");
          onDone();
        } catch (err) {
          toast.error(err instanceof Error ? err.message : "Could not save it.");
        } finally {
          setBusy(false);
        }
      }}
    >
      {!current && (
        <div className="grid gap-4 sm:grid-cols-2">
          <Field id="cp-scope" label="For a">
            <Select
              value={scope}
              onValueChange={(v) => {
                setScope(v as "team" | "project");
                setId("");
              }}
            >
              <SelectTrigger id="cp-scope">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="team">Team</SelectItem>
                <SelectItem value="project">Project</SelectItem>
              </SelectContent>
            </Select>
          </Field>
          <Field id="cp-id" label={scope === "team" ? "Team" : "Project"}>
            <Select value={id} onValueChange={setId}>
              <SelectTrigger id="cp-id">
                <SelectValue placeholder="Choose" />
              </SelectTrigger>
              <SelectContent>
                {options.map((o) => (
                  <SelectItem key={o.id} value={o.id}>
                    {o.name}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </Field>
        </div>
      )}
      <Field id="cp-enabled" label="Cache">
        <Select value={enabled} onValueChange={setEnabled}>
          <SelectTrigger id="cp-enabled">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value={KEEP}>As further out</SelectItem>
            <SelectItem value="true">Yes</SelectItem>
            <SelectItem value="false">No</SelectItem>
          </SelectContent>
        </Select>
      </Field>
      <Field id="cp-mode" label="Which requests">
        <Select value={mode} onValueChange={setMode}>
          <SelectTrigger id="cp-mode">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value={KEEP}>As further out</SelectItem>
            <SelectItem value="default_on">All, unless they opt out</SelectItem>
            <SelectItem value="default_off">Only those that opt in</SelectItem>
          </SelectContent>
        </Select>
      </Field>
      <Field id="cp-ttl" label="Kept for (seconds)" hint="Empty: as further out." error={ttlError}>
        <Input id="cp-ttl" inputMode="numeric" value={ttl} onChange={(e) => setTtl(e.target.value)} aria-describedby={ttlError ? "cp-ttl-error" : "cp-ttl-hint"} />
      </Field>
      <div className="flex justify-end">
        <Button type="submit" disabled={busy || !id || !!ttlError}>
          {busy && <LoaderCircleIcon className="animate-spin" />} Save
        </Button>
      </div>
    </form>
  );
}
