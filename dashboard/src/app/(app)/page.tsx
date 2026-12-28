"use client";

import { useQueries, useQuery } from "@tanstack/react-query";
import Link from "next/link";
import { Stat } from "@/components/overview/stat";
import { SpendChart } from "@/components/overview/spend-chart";
import { ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { ScopeNote } from "@/components/shell/scope-note";
import { useSession } from "@/lib/api/session";
import { count, money, percent } from "@/lib/format";
import { deploymentsHealth, stateOf, type DeploymentState } from "@/lib/health";
import { daysBetween, monthToDate, num, queryUsage, type UsageRow } from "@/lib/usage";

const TOP = 5;

function top(rows: UsageRow[], by: keyof UsageRow) {
  return rows
    .filter((r) => r[by])
    .sort((a, b) => num(b.spend) - num(a.spend) || num(b.requests) - num(a.requests))
    .slice(0, TOP);
}

function UsageCards() {
  const { from, to, today } = monthToDate();
  const daily = useQuery({
    queryKey: ["usage", "overview", "daily", from, to],
    queryFn: () => queryUsage({ from, to, group_by: ["day"], metrics: ["spend", "requests", "failures"] }),
  });
  const byModel = useQuery({
    queryKey: ["usage", "overview", "models", from, to],
    queryFn: () => queryUsage({ from, to, group_by: ["model_group"], metrics: ["spend", "requests"] }),
  });
  const byKey = useQuery({
    queryKey: ["usage", "overview", "keys", from, to],
    queryFn: () => queryUsage({ from, to, group_by: ["key"], metrics: ["spend", "requests"] }),
  });
  const topKeys = byKey.data ? top(byKey.data.rows, "key") : [];
  const keyNames = useQueries({
    queries: topKeys.map((r) => ({
      queryKey: ["key", r.key],
      queryFn: () => data(api.GET("/admin/v1/keys/{id}", { params: { path: { id: r.key! } } })),
      retry: false,
    })),
  });

  if (daily.error) return <ErrorState error={daily.error} retry={() => daily.refetch()} />;

  const rows = daily.data?.rows ?? [];
  const byDay = new Map(rows.map((r) => [r.day, r]));
  const month = rows.reduce(
    (t, r) => ({ spend: t.spend + num(r.spend), requests: t.requests + num(r.requests), failures: t.failures + num(r.failures) }),
    { spend: 0, requests: 0, failures: 0 },
  );
  const todayRow = byDay.get(today);
  const points = daysBetween(from, to).map((day) => ({ day, spend: num(byDay.get(day)?.spend), requests: num(byDay.get(day)?.requests) }));
  const loading = daily.isPending;

  return (
    <>
      <div className="grid gap-4 sm:grid-cols-2 lg:grid-cols-4">
        <Stat label="Spend today" value={money(todayRow?.spend)} detail={`${count(num(todayRow?.requests))} requests`} loading={loading} />
        <Stat label="Spend this month" value={money(month.spend)} detail={`since ${from}`} loading={loading} />
        <Stat label="Requests this month" value={count(month.requests, { compact: true })} loading={loading} />
        <Stat
          label="Error rate this month"
          value={percent(month.requests ? month.failures / month.requests : null)}
          detail={`${count(month.failures)} failed`}
          loading={loading}
        />
      </div>

      <Card>
        <CardHeader>
          <CardTitle>Spend per day</CardTitle>
          <CardDescription>This month, in UTC days</CardDescription>
        </CardHeader>
        <CardContent>{loading ? <Skeleton className="h-64" /> : <SpendChart points={points} />}</CardContent>
      </Card>

      <div className="grid gap-4 lg:grid-cols-2">
        <Card>
          <CardHeader>
            <CardTitle>Top models</CardTitle>
            <CardDescription>By spend this month</CardDescription>
          </CardHeader>
          <CardContent>
            {byModel.error ? (
              <ErrorState error={byModel.error} retry={() => byModel.refetch()} />
            ) : byModel.isPending ? (
              <Skeleton className="h-40" />
            ) : (
              <TopTable
                label="Model"
                rows={top(byModel.data.rows, "model_group").map((r) => ({ id: r.model_group!, name: r.model_group!, spend: r.spend, requests: r.requests }))}
              />
            )}
          </CardContent>
        </Card>
        <Card>
          <CardHeader>
            <CardTitle>Top keys</CardTitle>
            <CardDescription>By spend this month</CardDescription>
          </CardHeader>
          <CardContent>
            {byKey.error ? (
              <ErrorState error={byKey.error} retry={() => byKey.refetch()} />
            ) : byKey.isPending ? (
              <Skeleton className="h-40" />
            ) : (
              <TopTable
                label="Key"
                rows={topKeys.map((r, i) => {
                  const key = keyNames[i]?.data;
                  return {
                    id: r.key!,
                    name: key ? key.name || `${key.key_prefix}…${key.key_last4}` : `${r.key!.slice(0, 8)}…`,
                    href: `/keys/${r.key}`,
                    spend: r.spend,
                    requests: r.requests,
                  };
                })}
              />
            )}
          </CardContent>
        </Card>
      </div>
    </>
  );
}

function TopTable({ label, rows }: { label: string; rows: { id: string; name: string; href?: string; spend?: string | null; requests?: number | null }[] }) {
  if (rows.length === 0) return <p className="py-6 text-center text-sm text-muted-foreground">No requests this month yet.</p>;
  return (
    <Table>
      <TableHeader>
        <TableRow>
          <TableHead>{label}</TableHead>
          <TableHead className="text-right">Requests</TableHead>
          <TableHead className="text-right">Spend</TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {rows.map((r) => (
          <TableRow key={r.id}>
            <TableCell className="max-w-56 truncate font-medium">
              {r.href ? (
                <Link href={r.href} className="underline-offset-4 hover:underline">
                  {r.name}
                </Link>
              ) : (
                r.name
              )}
            </TableCell>
            <TableCell className="text-right tabular-nums">{count(num(r.requests))}</TableCell>
            <TableCell className="text-right tabular-nums">{money(r.spend)}</TableCell>
          </TableRow>
        ))}
      </TableBody>
    </Table>
  );
}

const STATE_BADGE: Record<DeploymentState, { label: string; variant: "success" | "warning" | "destructive" | "secondary" }> = {
  healthy: { label: "Healthy", variant: "success" },
  degraded: { label: "Recovering", variant: "warning" },
  down: { label: "Down", variant: "destructive" },
  unchecked: { label: "Not checked", variant: "secondary" },
};

function HealthCard() {
  const health = useQuery({ queryKey: ["deployments-health"], queryFn: deploymentsHealth, refetchInterval: 30_000 });
  return (
    <Card>
      <CardHeader>
        <CardTitle>Deployments</CardTitle>
        <CardDescription>Routing state now, refreshed every 30 seconds</CardDescription>
      </CardHeader>
      <CardContent>
        {health.error ? (
          <ErrorState error={health.error} retry={() => health.refetch()} />
        ) : health.isPending ? (
          <Skeleton className="h-16" />
        ) : health.data.length === 0 ? (
          <p className="text-sm text-muted-foreground">No deployments are configured.</p>
        ) : (
          <div className="grid gap-3">
            <div className="flex flex-wrap gap-2" data-testid="health-summary">
              {(Object.keys(STATE_BADGE) as DeploymentState[]).map((s) => {
                const n = health.data.filter((d) => stateOf(d) === s).length;
                return n > 0 ? (
                  <Badge key={s} variant={STATE_BADGE[s].variant}>
                    {n} {STATE_BADGE[s].label.toLowerCase()}
                  </Badge>
                ) : null;
              })}
            </div>
            {health.data.some((d) => stateOf(d) === "down") && (
              <ul className="grid gap-1 text-sm">
                {health.data
                  .filter((d) => stateOf(d) === "down")
                  .map((d) => (
                    <li key={d.id} className="flex flex-wrap gap-x-2">
                      <span className="font-medium">{d.id}</span>
                      <span className="text-muted-foreground">
                        {d.model_group} · {d.provider}
                        {d.health?.error && ` · ${d.health.error}`}
                      </span>
                    </li>
                  ))}
              </ul>
            )}
          </div>
        )}
      </CardContent>
    </Card>
  );
}

export default function OverviewPage() {
  const { can, session } = useSession();
  return (
    <>
      <PageHeader title="Overview" description={`Signed in as ${session.user.email}`} />
      <ScopeNote permission="usage:read" what="usage" />
      {/* The gateway totals only what this person may see: everything, their org's, or their own. */}
      <UsageCards />
      {can("models:read") && <HealthCard />}
    </>
  );
}
