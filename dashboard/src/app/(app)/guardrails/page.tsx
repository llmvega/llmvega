"use client";

import { keepPreviousData, useQuery, useQueryClient } from "@tanstack/react-query";
import { PlusIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useState } from "react";
import { useConfirm } from "@/components/confirm";
import { Submissions } from "@/components/guardrails/submissions";
import { targetHref, useTargetNames } from "@/components/guardrails/target-names";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { count, relative } from "@/lib/format";
import { describeGuardrail, describeReach, PHASE_LABEL, type Guardrail, type GuardrailAttachment } from "@/lib/guardrails";
import { windowStart, WINDOWS, type LogWindow } from "@/lib/requests";

const REPORT_WINDOWS = WINDOWS.filter((w) => w.value !== "all");

function ms(v: number | null | undefined) {
  return v == null ? "—" : `${v < 10 ? v.toFixed(1) : Math.round(v)} ms`;
}

export default function GuardrailsPage() {
  const { can, canAt } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [window, setWindow] = useState<Exclude<LogWindow, "all">>("24h");
  const guardrails = useQuery({
    queryKey: ["guardrails"],
    queryFn: async () => (await data(api.GET("/admin/v1/guardrails"))) as unknown as { data: Guardrail[] },
  });
  const attachments = useQuery({
    queryKey: ["guardrail-attachments"],
    queryFn: async () => (await data(api.GET("/admin/v1/guardrail_attachments"))) as unknown as { data: GuardrailAttachment[] },
  });
  const from = windowStart(window);
  const report = useQuery({
    queryKey: ["guardrail-report", window],
    queryFn: () => data(api.GET("/admin/v1/metrics/guardrails", { params: { query: { ...(from ? { from } : {}) } } })),
    enabled: can("requests:read"),
    placeholderData: keepPreviousData,
  });
  const names = useTargetNames(attachments.data?.data ?? []);
  const admin = canAt("guardrails:write", { type: "instance" });
  const list = guardrails.data?.data ?? [];

  return (
    <>
      <PageHeader
        title="Guardrails"
        description="Checks on what is sent to models and what they answer: built into the gateway, or a service of your own or a vendor's."
        actions={
          admin ? (
            <Button asChild>
              <Link href="/guardrails/new">
                <PlusIcon /> Add a guardrail
              </Link>
            </Button>
          ) : (
            can("guardrails:write") && (
              <Button asChild variant="outline">
                <Link href="/guardrails/new">
                  <PlusIcon /> Ask for a guardrail
                </Link>
              </Button>
            )
          )
        }
      />
      {guardrails.error ? (
        <ErrorState error={guardrails.error} retry={() => guardrails.refetch()} />
      ) : guardrails.isPending ? (
        <Skeleton className="h-48" />
      ) : list.length === 0 ? (
        <EmptyState
          title="No guardrails yet"
          action={
            admin && (
              <Button asChild>
                <Link href="/guardrails/new">
                  <PlusIcon /> Add a guardrail
                </Link>
              </Button>
            )
          }
        >
          A guardrail applies to every request, to some models, or where it is attached: to a key, a team, a project, an organization, a model or a tag, or through a policy.
        </EmptyState>
      ) : (
        <div className="rounded-lg border">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>Checks</TableHead>
                <TableHead>Applies to</TableHead>
                <TableHead>When</TableHead>
                <TableHead>State</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {list.map((g) => (
                <TableRow key={g.id} data-testid={`guardrail-${g.name}`}>
                  <TableCell>
                    <Link href={`/guardrails/${encodeURIComponent(g.id)}`} className="font-mono font-medium underline-offset-4 hover:underline">
                      {g.name}
                    </Link>
                  </TableCell>
                  <TableCell className="max-w-80 text-muted-foreground">{g.error ? <span className="text-destructive">{g.error}</span> : describeGuardrail(g)}</TableCell>
                  <TableCell>{describeReach(g)}</TableCell>
                  <TableCell className="text-muted-foreground">{(g.phases ?? ["pre_call"]).map((p) => PHASE_LABEL[p]).join(", ")}</TableCell>
                  <TableCell>
                    <div className="flex flex-wrap gap-1">
                      {g.enabled === false ? <Badge variant="outline">Off</Badge> : <Badge variant="secondary">On</Badge>}
                      {g.breaker_open && <Badge variant="destructive">Skipped: failing</Badge>}
                      {g.source === "file" && <Badge variant="outline">Configuration file</Badge>}
                    </div>
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}

      <Submissions />

      {can("requests:read") && (
        <Card>
          <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-4">
            <div className="grid gap-1.5">
              <CardTitle>What they did</CardTitle>
              <CardDescription>Every check made on the requests you may see, from the request log.</CardDescription>
            </div>
            <Select value={window} onValueChange={(v) => setWindow(v as typeof window)}>
              <SelectTrigger className="w-44" aria-label="Over">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {REPORT_WINDOWS.map((w) => (
                  <SelectItem key={w.value} value={w.value}>
                    {w.label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </CardHeader>
          <CardContent>
            {report.error ? (
              <ErrorState error={report.error} retry={() => report.refetch()} />
            ) : report.isPending ? (
              <Skeleton className="h-32" />
            ) : (report.data?.data.length ?? 0) === 0 ? (
              <p className="text-sm text-muted-foreground">No checks in this time.</p>
            ) : (
              <Table aria-label="What each guardrail did">
                <TableHeader>
                  <TableRow>
                    <TableHead>Guardrail</TableHead>
                    <TableHead className="text-right">Checks</TableHead>
                    <TableHead className="text-right">Let through</TableHead>
                    <TableHead className="text-right">Blocked</TableHead>
                    <TableHead className="text-right">Masked</TableHead>
                    <TableHead className="text-right">Failed</TableHead>
                    <TableHead className="text-right">Skipped</TableHead>
                    <TableHead className="text-right">Average</TableHead>
                    <TableHead className="text-right">95th percentile</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {report.data!.data.map((r) => (
                    <TableRow key={r.guardrail ?? "?"} data-testid={`report-${r.guardrail}`}>
                      <TableCell className="font-mono">{r.guardrail}</TableCell>
                      <TableCell className="text-right">{count(r.checks)}</TableCell>
                      <TableCell className="text-right">{count(r.allowed)}</TableCell>
                      <TableCell className="text-right">{count(r.blocked)}</TableCell>
                      <TableCell className="text-right">{count(r.masked)}</TableCell>
                      <TableCell className="text-right">{count(r.failed)}</TableCell>
                      <TableCell className="text-right">{count(r.skipped)}</TableCell>
                      <TableCell className="text-right">{ms(r.avg_ms)}</TableCell>
                      <TableCell className="text-right">{ms(r.p95_ms)}</TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            )}
          </CardContent>
        </Card>
      )}

      <Card>
        <CardHeader>
          <CardTitle>Where they are attached</CardTitle>
          <CardDescription>Attach a guardrail from its own page. Policies attach sets of guardrails at once.</CardDescription>
        </CardHeader>
        <CardContent>
          {attachments.error ? (
            <ErrorState error={attachments.error} retry={() => attachments.refetch()} />
          ) : (attachments.data?.data.length ?? 0) === 0 ? (
            <p className="text-sm text-muted-foreground">Nothing you may see has a guardrail attached.</p>
          ) : (
            <Table aria-label="Attachments">
              <TableHeader>
                <TableRow>
                  <TableHead>Guardrail</TableHead>
                  <TableHead>Attached to</TableHead>
                  <TableHead>When</TableHead>
                  <TableHead>
                    <span className="sr-only">Actions</span>
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {attachments.data!.data.map((a) => {
                  const href = targetHref(a.target_type, a.target_id);
                  const label = names.label(a.target_type, a.target_id);
                  return (
                    <TableRow key={a.id}>
                      <TableCell className="font-mono">{a.guardrail}</TableCell>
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
                          aria-label={`Detach ${a.guardrail} from ${label}`}
                          onClick={() =>
                            confirm({
                              title: `Detach ${a.guardrail}?`,
                              body: `It stops applying to ${label} from the next request, on every instance.`,
                              confirm: "Detach",
                              destructive: true,
                              done: "Detached",
                              action: async () => {
                                await data(api.DELETE("/admin/v1/guardrail_attachments/{id}", { params: { path: { id: a.id } } }));
                                await queryClient.invalidateQueries({ queryKey: ["guardrail-attachments"] });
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
      {dialog}
    </>
  );
}
