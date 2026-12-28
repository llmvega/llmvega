"use client";

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { CircleAlertIcon, CircleCheckIcon, RefreshCwIcon } from "lucide-react";
import Link from "next/link";
import { toast } from "sonner";
import { HealthHistory } from "@/components/health/history";
import { Instances } from "@/components/health/instances";
import { ErrorState, PageHeader } from "@/components/states";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { count, dateTime, percent, relative } from "@/lib/format";
import { deploymentsHealth, stateOf, type DeploymentState } from "@/lib/health";
import { millis } from "@/lib/requests";

const SERVICES: Record<string, { label: string; what: string }> = {
  database: { label: "Database", what: "Keys, settings, usage and the logs." },
  routing_state: { label: "Routing state", what: "Which deployments are healthy, shared by every instance." },
  rate_limit_counters: { label: "Rate limit counters", what: "Shared by every instance, so limits hold across them." },
};

const STATE: Record<DeploymentState, { label: string; variant: "success" | "warning" | "destructive" | "secondary" }> = {
  healthy: { label: "Healthy", variant: "success" },
  degraded: { label: "Being retried", variant: "warning" },
  down: { label: "Down", variant: "destructive" },
  unchecked: { label: "Not checked", variant: "secondary" },
};

const BREAKER: Record<string, string> = { closed: "Taking requests", open: "Resting after failures", half_open: "Trying a few requests" };

function Instance() {
  const status = useQuery({ queryKey: ["status"], queryFn: () => data(api.GET("/admin/v1/status")), refetchInterval: 15_000 });
  if (status.error) return <ErrorState error={status.error} retry={() => status.refetch()} />;
  if (status.isPending) return <Skeleton className="h-48" />;
  const s = status.data;
  const down = s.services.filter((x) => !x.up);
  const records = s.usage_records;
  return (
    <>
      {(!s.ready || down.length > 0) && (
        <Alert variant="destructive">
          <CircleAlertIcon />
          <AlertTitle>{!s.ready ? "This instance is shutting down" : `${down.length === 1 ? "A service" : "Services"} this instance needs ${down.length === 1 ? "is" : "are"} not answering`}</AlertTitle>
          <AlertDescription>
            {!s.ready ? "It takes no new requests while it finishes those it has." : down.map((x) => SERVICES[x.name]?.label ?? x.name).join(", ")}
          </AlertDescription>
        </Alert>
      )}
      <div className="grid gap-4 lg:grid-cols-2">
        <Card>
          <CardHeader>
            <CardTitle>This instance</CardTitle>
            <CardDescription>
              Version {s.version}, running since {dateTime(s.started_at)} ({relative(s.started_at)}). Each instance checks for itself: this is the one that answered.
            </CardDescription>
          </CardHeader>
          <CardContent>
            <ul className="grid gap-3" aria-label="Services">
              {s.services.map((x) => (
                <li key={x.name} className="flex items-start justify-between gap-4" data-testid={`service-${x.name}`}>
                  <div>
                    <div className="flex items-center gap-2 font-medium">
                      {x.up ? <CircleCheckIcon className="size-4 text-success" aria-hidden /> : <CircleAlertIcon className="size-4 text-destructive" aria-hidden />}
                      {SERVICES[x.name]?.label ?? x.name}
                    </div>
                    <p className="text-xs text-muted-foreground">{x.error ?? SERVICES[x.name]?.what}</p>
                  </div>
                  <Badge variant={x.up ? "success" : "destructive"}>{x.up ? `Up · ${millis(x.took_ms)}` : "Down"}</Badge>
                </li>
              ))}
            </ul>
          </CardContent>
        </Card>
        {records && (
          <Card>
            <CardHeader>
              <CardTitle>Records of requests</CardTitle>
              <CardDescription>What became of the records behind usage and the request log, since this instance started.</CardDescription>
            </CardHeader>
            <CardContent className="grid gap-3">
              <dl className="grid grid-cols-2 gap-x-6 gap-y-2 text-sm" data-testid="usage-records">
                <dt className="text-muted-foreground">Made</dt>
                <dd className="tabular-nums">{count(records.emitted)}</dd>
                <dt className="text-muted-foreground">Written</dt>
                <dd className="tabular-nums">{count(records.written)}</dd>
                <dt className="text-muted-foreground">Waiting to be written</dt>
                <dd className="tabular-nums">{count(records.queued + records.waiting_files)}</dd>
                <dt className="text-muted-foreground">Kept on disk while the database was away</dt>
                <dd className="tabular-nums">{count(records.kept_on_disk)}</dd>
                <dt className="text-muted-foreground">Lost</dt>
                <dd className="tabular-nums">{count(records.lost)}</dd>
              </dl>
              {records.lost > 0 && (
                <p className="text-sm text-destructive">{count(records.lost)} requests are missing from usage, budgets and the request log: they could be neither written nor kept.</p>
              )}
            </CardContent>
          </Card>
        )}
      </div>
      {s.log_destinations && s.log_destinations.length > 0 && (
        <Card>
          <CardHeader>
            <CardTitle>Log deliveries</CardTitle>
            <CardDescription>
              Where request logs are sent, and how sending has gone from this instance since it started. Waiting counts every instance.
            </CardDescription>
          </CardHeader>
          <CardContent>
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Destination</TableHead>
                  <TableHead className="text-right">Delivered</TableHead>
                  <TableHead className="text-right">Failed tries</TableHead>
                  <TableHead className="text-right">Given up on</TableHead>
                  <TableHead className="text-right">Dropped</TableHead>
                  <TableHead className="text-right">Waiting</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {s.log_destinations.map((d) => (
                  <TableRow key={d.id}>
                    <TableCell>
                      <div className="font-medium">{d.name}</div>
                      <div className="text-xs text-muted-foreground">
                        {d.kind} · {d.owner === "instance" ? "every request" : `one ${d.owner}'s requests`}
                      </div>
                    </TableCell>
                    <TableCell className="text-right tabular-nums">{count(d.delivered)}</TableCell>
                    <TableCell className="text-right tabular-nums">{count(d.failed_attempts)}</TableCell>
                    <TableCell className={`text-right tabular-nums ${d.dead_lettered ? "text-destructive" : ""}`}>{count(d.dead_lettered)}</TableCell>
                    <TableCell className={`text-right tabular-nums ${d.dropped ? "text-destructive" : ""}`}>{count(d.dropped)}</TableCell>
                    <TableCell className="text-right tabular-nums">{count(d.waiting)}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </CardContent>
        </Card>
      )}
    </>
  );
}

function Deployments() {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const health = useQuery({ queryKey: ["deployments-health"], queryFn: deploymentsHealth, refetchInterval: 15_000 });
  const checkNow = useMutation({
    mutationFn: async () => (await data(api.POST("/admin/v1/deployments/health:check"))).data,
    onSuccess: (fresh) => {
      queryClient.setQueryData(["deployments-health"], fresh);
      toast.success("Every deployment checked");
    },
    onError: (e) => toast.error(e instanceof Error ? e.message : "Could not check the deployments."),
  });
  return (
    <Card>
      <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-2">
        <div className="space-y-1">
          <CardTitle>Deployments</CardTitle>
          <CardDescription>How each is doing now, as this instance routes to it.</CardDescription>
        </div>
        {can("deployments:write") && (
          <Button size="sm" variant="outline" onClick={() => checkNow.mutate()} disabled={checkNow.isPending}>
            <RefreshCwIcon className={checkNow.isPending ? "animate-spin" : undefined} /> Check every deployment now
          </Button>
        )}
      </CardHeader>
      <CardContent>
        {health.error ? (
          <ErrorState error={health.error} retry={() => health.refetch()} />
        ) : health.isPending ? (
          <Skeleton className="h-40" />
        ) : health.data.length === 0 ? (
          <p className="text-sm text-muted-foreground">No deployments yet.</p>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Deployment</TableHead>
                <TableHead>State</TableHead>
                <TableHead className="text-right">Now</TableHead>
                <TableHead className="text-right">Latency</TableHead>
                <TableHead className="text-right">Recent failures</TableHead>
                <TableHead>Last check</TableHead>
                <TableHead>
                  <span className="sr-only">History</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {health.data.map((d) => {
                const state = STATE[stateOf(d)];
                return (
                  <TableRow key={d.id} data-testid={`deployment-${d.id}`}>
                    <TableCell>
                      <div className="font-medium">{d.model_group}</div>
                      <div className="text-xs text-muted-foreground">
                        {d.provider} · {d.model}
                      </div>
                    </TableCell>
                    <TableCell>
                      <Badge variant={state.variant}>{state.label}</Badge>
                      <div className="mt-1 text-xs text-muted-foreground">
                        {BREAKER[d.breaker] ?? d.breaker}
                        {d.cooldown_remaining_ms ? `, for ${millis(d.cooldown_remaining_ms)}` : ""}
                      </div>
                    </TableCell>
                    <TableCell className="text-right text-sm tabular-nums">
                      {count(d.in_flight)} in flight
                      <div className="text-xs text-muted-foreground">{count(d.requests_this_minute)} this minute</div>
                    </TableCell>
                    <TableCell className="text-right tabular-nums">
                      {millis(d.latency_ms)}
                      {d.ttft_ms != null && <div className="text-xs text-muted-foreground">first token {millis(d.ttft_ms)}</div>}
                    </TableCell>
                    <TableCell className="text-right tabular-nums">{count(d.recent_failures)}</TableCell>
                    <TableCell className="text-sm">
                      {d.health ? (
                        <>
                          <span className={d.health.healthy ? "" : "text-destructive"}>{d.health.healthy ? "Passed" : "Failed"}</span>{" "}
                          <span className="text-muted-foreground">{relative(new Date(d.health.checked_at_ms).toISOString())}</span>
                          {d.health.error && <div className="max-w-64 truncate text-xs text-destructive" title={d.health.error}>{d.health.error}</div>}
                        </>
                      ) : (
                        <span className="text-muted-foreground">Never</span>
                      )}
                    </TableCell>
                    <TableCell className="text-right">
                      <HealthHistory deployment={d.id} label={`${d.model_group} · ${d.provider} · ${d.model}`} />
                    </TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        )}
      </CardContent>
    </Card>
  );
}

function LastDay() {
  const metrics = useQuery({ queryKey: ["metrics", "models"], queryFn: () => data(api.GET("/admin/v1/metrics/models")), refetchInterval: 60_000 });
  const errors = useQuery({ queryKey: ["errors"], queryFn: () => data(api.GET("/admin/v1/errors")), refetchInterval: 60_000 });
  // Failures by how they failed, over the whole day.
  const byCode = new Map<string, { code: string; status: number; requests: number }>();
  for (const e of errors.data?.data ?? []) {
    const code = e.error_code ?? "unknown";
    const key = `${code}:${e.http_status}`;
    const seen = byCode.get(key) ?? { code, status: e.http_status, requests: 0 };
    seen.requests += e.requests;
    byCode.set(key, seen);
  }
  const failures = [...byCode.values()].sort((a, b) => b.requests - a.requests);
  return (
    <div className="grid gap-4 xl:grid-cols-[2fr_1fr]">
      <Card>
        <CardHeader>
          <CardTitle>The last 24 hours, by deployment</CardTitle>
          <CardDescription>From the request log, across every instance. Latency is of requests that succeeded.</CardDescription>
        </CardHeader>
        <CardContent>
          {metrics.error ? (
            <ErrorState error={metrics.error} retry={() => metrics.refetch()} />
          ) : metrics.isPending ? (
            <Skeleton className="h-40" />
          ) : metrics.data.data.length === 0 ? (
            <p className="text-sm text-muted-foreground">No requests in the last 24 hours.</p>
          ) : (
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Deployment</TableHead>
                  <TableHead className="text-right">Requests</TableHead>
                  <TableHead className="text-right">Failed</TableHead>
                  <TableHead className="text-right">Latency p50 · p95 · p99</TableHead>
                  <TableHead className="text-right">First token p50</TableHead>
                  <TableHead className="text-right">Tokens a second</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {metrics.data.data.map((m) => (
                  <TableRow key={`${m.model_group}:${m.deployment_id}`}>
                    <TableCell>
                      <div className="font-medium">{m.model_group ?? "—"}</div>
                      <div className="text-xs text-muted-foreground">{m.deployment_id ?? "no deployment reached"}</div>
                    </TableCell>
                    <TableCell className="text-right tabular-nums">{count(m.requests)}</TableCell>
                    <TableCell className="text-right tabular-nums">{percent(m.requests ? m.failures / m.requests : null)}</TableCell>
                    <TableCell className="text-right tabular-nums">
                      {millis(m.latency_p50_ms)} · {millis(m.latency_p95_ms)} · {millis(m.latency_p99_ms)}
                    </TableCell>
                    <TableCell className="text-right tabular-nums">{millis(m.first_token_p50_ms)}</TableCell>
                    <TableCell className="text-right tabular-nums">{m.tokens_per_second == null ? "—" : m.tokens_per_second.toFixed(1)}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          )}
        </CardContent>
      </Card>
      <Card>
        <CardHeader>
          <CardTitle>How requests failed</CardTitle>
          <CardDescription>The last 24 hours. Each opens those requests.</CardDescription>
        </CardHeader>
        <CardContent>
          {errors.error ? (
            <ErrorState error={errors.error} retry={() => errors.refetch()} />
          ) : errors.isPending ? (
            <Skeleton className="h-40" />
          ) : failures.length === 0 ? (
            <p className="text-sm text-muted-foreground">Nothing failed.</p>
          ) : (
            <ul className="grid gap-2" aria-label="Failures">
              {failures.map((f) => (
                <li key={`${f.code}:${f.status}`} className="flex items-center justify-between gap-2 text-sm">
                  <Link
                    href={f.code === "unknown" ? "/logs?status=error" : `/logs?status=error&error_code=${encodeURIComponent(f.code)}`}
                    className="font-mono text-xs underline-offset-4 hover:underline"
                  >
                    {f.code} · {f.status}
                  </Link>
                  <span className="tabular-nums">{count(f.requests)}</span>
                </li>
              ))}
            </ul>
          )}
        </CardContent>
      </Card>
    </div>
  );
}

export default function HealthPage() {
  const { can, canAt } = useSession();
  const instance = canAt("models:read", { type: "instance" });
  return (
    <>
      <PageHeader title="Health" description="Whether the gateway, the services it needs, and the deployments behind it are working." />
      {instance ? (
        <>
          <Instance />
          <Instances />
          <Deployments />
        </>
      ) : (
        <p className="text-sm text-muted-foreground">How the instance and its deployments are doing is shown to those who run the whole instance.</p>
      )}
      {can("requests:read") && <LastDay />}
    </>
  );
}
