"use client";

import { useQuery } from "@tanstack/react-query";
import { PlusIcon, TriangleAlertIcon, XIcon } from "lucide-react";
import Link from "next/link";
import { useRouter, useSearchParams } from "next/navigation";
import { Suspense, useState } from "react";
import { ExportButton } from "@/components/export-button";
import { Stat } from "@/components/overview/stat";
import { ErrorState, PageHeader } from "@/components/states";
import { BreakdownChart } from "@/components/usage/breakdown-chart";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data, type Schemas } from "@/lib/api/client";
import { ScopeNote } from "@/components/shell/scope-note";
import { useSession } from "@/lib/api/session";
import { ENTITY_LABEL, entityHref, useNames } from "@/lib/entities";
import { count, money, percent } from "@/lib/format";
import { daysBetween, NONE, num, OTHER, queryUsage, rangeOf, stackByDay, type RangePreset, type StackMetric } from "@/lib/usage";

type Filters = Schemas["UsageFilters"];
type FilterName = keyof Filters;

const DIMENSIONS = ["model_group", "provider", "deployment", "call_type", "key", "team", "project", "organization", "user", "customer", "tag"] as const;
type Dimension = (typeof DIMENSIONS)[number];
const FILTERABLE: FilterName[] = ["model_group", "provider", "deployment", "call_type", "key", "team", "project", "organization", "user", "customer", "tag"];
/** Only one of these can be named in a query, whether to break down or to filter by. */
const VIEWS = ["user", "customer", "tag"];

const PRESETS: { value: RangePreset | "custom"; label: string }[] = [
  { value: "7d", label: "Last 7 days" },
  { value: "30d", label: "Last 30 days" },
  { value: "90d", label: "Last 90 days" },
  { value: "month", label: "This month" },
  { value: "last_month", label: "Last month" },
  { value: "custom", label: "Between dates" },
];

const METRICS: { value: StackMetric; label: string }[] = [
  { value: "spend", label: "Spend" },
  { value: "requests", label: "Requests" },
  { value: "total_tokens", label: "Tokens" },
];

function filtersFrom(params: URLSearchParams): Filters {
  const out: Filters = {};
  for (const name of FILTERABLE) {
    const values = params.getAll(name).filter(Boolean);
    if (values.length) out[name] = values;
  }
  return out;
}

function FilterPicker({ onAdd, taken }: { onAdd: (name: FilterName, value: string) => void; taken: Filters }) {
  const { can } = useSession();
  const [name, setName] = useState<FilterName>("model_group");
  const [value, setValue] = useState("");
  const listed = name === "team" || name === "organization" || name === "project";
  const lists = useQuery({
    queryKey: [name === "team" ? "teams" : name === "organization" ? "organizations" : "projects", "all"],
    queryFn: () =>
      name === "team"
        ? data(api.GET("/admin/v1/teams", { params: { query: { limit: "200" } } }))
        : name === "organization"
          ? data(api.GET("/admin/v1/organizations", { params: { query: { limit: "200" } } }))
          : data(api.GET("/admin/v1/projects", { params: { query: { limit: "200" } } })),
    enabled: listed && can(`${name === "organization" ? "organizations" : `${name}s`}:read`),
  });
  // A view already chosen rules out the other two.
  const viewTaken = VIEWS.find((v) => (taken[v as FilterName]?.length ?? 0) > 0);
  const options = FILTERABLE.filter((f) => !VIEWS.includes(f) || !viewTaken || f === viewTaken);
  return (
    <form
      className="flex flex-wrap items-end gap-2"
      onSubmit={(e) => {
        e.preventDefault();
        if (value.trim()) onAdd(name, value.trim());
        setValue("");
      }}
    >
      <div className="grid gap-1.5">
        <Label htmlFor="f-name">Only where</Label>
        <Select
          value={name}
          onValueChange={(v) => {
            setName(v as FilterName);
            setValue("");
          }}
        >
          <SelectTrigger id="f-name" className="w-48">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {options.map((f) => (
              <SelectItem key={f} value={f}>
                {ENTITY_LABEL[f] ?? f}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>
      <div className="grid gap-1.5">
        <Label htmlFor="f-value">is</Label>
        {listed ? (
          <Select value={value} onValueChange={setValue}>
            <SelectTrigger id="f-value" className="w-56">
              <SelectValue placeholder="Choose" />
            </SelectTrigger>
            <SelectContent>
              {(lists.data?.data ?? []).map((x) => (
                <SelectItem key={x.id} value={x.id}>
                  {x.name}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        ) : (
          <Input id="f-value" className="w-56" placeholder={name === "key" || name === "user" ? "Its id" : "Its name"} value={value} onChange={(e) => setValue(e.target.value)} />
        )}
      </div>
      <Button type="submit" variant="outline" disabled={!value.trim()}>
        <PlusIcon /> Add the filter
      </Button>
    </form>
  );
}

function FilterChip({ name, value, onRemove }: { name: FilterName; value: string; onRemove: () => void }) {
  const label = useNames(name, [value])(value);
  return (
    <Badge variant="secondary" className="gap-1">
      {ENTITY_LABEL[name] ?? name}: {label}
      <button type="button" aria-label={`Remove the filter ${ENTITY_LABEL[name] ?? name} ${label}`} onClick={onRemove} className="rounded-sm hover:text-destructive">
        <XIcon />
      </button>
    </Badge>
  );
}

function Usage() {
  const router = useRouter();
  const params = useSearchParams();
  const [preset, setPreset] = useState<RangePreset | "custom">((params.get("range") as RangePreset | null) ?? "30d");
  const [custom, setCustom] = useState(() => rangeOf("30d"));
  const [dimension, setDimension] = useState<Dimension>((params.get("by") as Dimension | null) ?? "model_group");
  const [metric, setMetric] = useState<StackMetric>("spend");
  const [filters, setFilters] = useState<Filters>(() => filtersFrom(params));
  const range = preset === "custom" ? custom : rangeOf(preset);
  const days = range.from <= range.to ? daysBetween(range.from, range.to) : [];

  const setFiltersAndUrl = (next: Filters) => {
    setFilters(next);
    const q = new URLSearchParams();
    for (const [name, values] of Object.entries(next)) for (const v of values ?? []) q.append(name, v);
    router.replace(`/usage${q.size ? `?${q}` : ""}`);
  };

  // A view named by a filter decides which breakdowns can go with it.
  const viewFiltered = VIEWS.find((v) => (filters[v as FilterName]?.length ?? 0) > 0);
  const dimensions = DIMENSIONS.filter((d) => !VIEWS.includes(d) || !viewFiltered || d === viewFiltered);
  const by = dimensions.includes(dimension) ? dimension : "model_group";
  const base = { from: range.from, to: range.to, filters };
  const valid = days.length > 0 && days.length <= 366;

  const totals = useQuery({
    queryKey: ["usage", "totals", base],
    queryFn: () => queryUsage({ ...base, group_by: [], metrics: [] }),
    enabled: valid,
  });
  const daily = useQuery({
    queryKey: ["usage", "daily", base, by],
    queryFn: () => queryUsage({ ...base, group_by: ["day", by], metrics: ["spend", "requests", "total_tokens"] }),
    enabled: valid,
  });
  const grouped = useQuery({
    queryKey: ["usage", "grouped", base, by],
    queryFn: () => queryUsage({ ...base, group_by: [by], metrics: ["spend", "requests", "failures", "total_tokens", "avg_latency_ms"] }),
    enabled: valid,
  });

  const t = (totals.data?.rows[0] ?? {}) as Record<string, string | number | null>;
  const groups = ((grouped.data?.rows ?? []) as Record<string, string | number | null>[]).sort((a, b) => num(b.spend) - num(a.spend) || num(b.requests) - num(a.requests));
  const name = useNames(by, groups.map((g) => (g[by] == null ? null : String(g[by]))));
  const spendTotal = num(t.spend);
  const stacked = stackByDay((daily.data?.rows ?? []) as Record<string, unknown>[], by, metric, days);
  const label = (key: string) => (key === OTHER ? "Everything else" : key === NONE ? `No ${(ENTITY_LABEL[by] ?? by).toLowerCase()}` : name(key));
  const error = totals.error ?? daily.error ?? grouped.error;
  const truncated = daily.data?.truncated || grouped.data?.truncated;

  return (
    <>
      <PageHeader
        title="Usage"
        description="Spend, requests and tokens by day, for whatever you choose. Days are UTC."
        actions={valid && <ExportButton kind="usage" query={{ ...base, group_by: ["day", by], metrics: [] }} />}
      />
      <ScopeNote permission="usage:read" what="usage" />
      <div className="flex flex-wrap items-end gap-4">
        <div className="grid gap-1.5">
          <Label htmlFor="u-range">When</Label>
          <Select value={preset} onValueChange={(v) => setPreset(v as RangePreset | "custom")}>
            <SelectTrigger id="u-range" className="w-44">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {PRESETS.map((p) => (
                <SelectItem key={p.value} value={p.value}>
                  {p.label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
        {preset === "custom" && (
          <>
            <div className="grid gap-1.5">
              <Label htmlFor="u-from">From</Label>
              <Input id="u-from" type="date" value={custom.from} max={custom.to} onChange={(e) => setCustom((c) => ({ ...c, from: e.target.value }))} />
            </div>
            <div className="grid gap-1.5">
              <Label htmlFor="u-to">To</Label>
              <Input id="u-to" type="date" value={custom.to} min={custom.from} onChange={(e) => setCustom((c) => ({ ...c, to: e.target.value }))} />
            </div>
          </>
        )}
        <div className="grid gap-1.5">
          <Label htmlFor="u-by">Broken down by</Label>
          <Select value={by} onValueChange={(v) => setDimension(v as Dimension)}>
            <SelectTrigger id="u-by" className="w-48">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {dimensions.map((d) => (
                <SelectItem key={d} value={d}>
                  {ENTITY_LABEL[d] ?? d}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
        <div className="grid gap-1.5">
          <Label htmlFor="u-metric">Chart</Label>
          <Select value={metric} onValueChange={(v) => setMetric(v as StackMetric)}>
            <SelectTrigger id="u-metric" className="w-36">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {METRICS.map((m) => (
                <SelectItem key={m.value} value={m.value}>
                  {m.label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
      </div>
      <div className="grid gap-3">
        <FilterPicker
          taken={filters}
          onAdd={(n, v) => {
            const current = filters[n] ?? [];
            if (!current.includes(v)) setFiltersAndUrl({ ...filters, [n]: [...current, v] });
          }}
        />
        {Object.keys(filters).length > 0 && (
          <div className="flex flex-wrap gap-2" aria-label="Filters">
            {Object.entries(filters).flatMap(([n, values]) =>
              (values ?? []).map((v) => (
                <FilterChip
                  key={`${n}:${v}`}
                  name={n as FilterName}
                  value={v}
                  onRemove={() => {
                    const left = (filters[n as FilterName] ?? []).filter((x) => x !== v);
                    const next = { ...filters, [n]: left };
                    if (!left.length) delete next[n as FilterName];
                    setFiltersAndUrl(next);
                  }}
                />
              )),
            )}
          </div>
        )}
      </div>

      {!valid ? (
        <Alert variant="warning">
          <TriangleAlertIcon />
          <AlertDescription>Choose a start no later than the end, and at most 366 days apart.</AlertDescription>
        </Alert>
      ) : error ? (
        <ErrorState error={error} />
      ) : (
        <>
          <div className="grid gap-4 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-6">
            <Stat label="Spend" value={money(t.spend)} loading={totals.isPending} />
            <Stat label="Requests" value={count(num(t.requests))} loading={totals.isPending} />
            <Stat label="Failed" value={percent(num(t.requests) ? num(t.failures) / num(t.requests) : 0)} detail={`${count(num(t.failures))} requests`} loading={totals.isPending} />
            <Stat label="Tokens" value={count(num(t.total_tokens), { compact: true })} detail={`${count(num(t.prompt_tokens), { compact: true })} in · ${count(num(t.completion_tokens), { compact: true })} out`} loading={totals.isPending} />
            <Stat label="Saved by caching" value={money(t.cache_savings)} detail={`${count(num(t.cache_read_tokens), { compact: true })} prompt tokens read from cache`} loading={totals.isPending} />
            <Stat label="Average latency" value={t.avg_latency_ms == null ? "—" : `${count(Math.round(num(t.avg_latency_ms)))} ms`} loading={totals.isPending} />
          </div>
          {truncated && (
            <Alert variant="warning">
              <TriangleAlertIcon />
              <AlertDescription>More rows matched than one answer holds, so what is shown is incomplete. Narrow the range or the filters, or export it.</AlertDescription>
            </Alert>
          )}
          <Card>
            <CardHeader>
              <CardTitle>{METRICS.find((m) => m.value === metric)?.label} per day</CardTitle>
              <CardDescription>
                By {(ENTITY_LABEL[by] ?? by).toLowerCase()}, {range.from} to {range.to}
              </CardDescription>
            </CardHeader>
            <CardContent>
              {daily.isPending ? (
                <Skeleton className="h-72" />
              ) : (
                <BreakdownChart
                  points={stacked.points}
                  series={stacked.keys.map((k) => ({ key: k, label: label(k) }))}
                  metric={metric}
                  label={`${METRICS.find((m) => m.value === metric)?.label} per day by ${ENTITY_LABEL[by] ?? by}`}
                />
              )}
            </CardContent>
          </Card>
          <Card>
            <CardHeader>
              <CardTitle>By {(ENTITY_LABEL[by] ?? by).toLowerCase()}</CardTitle>
              <CardDescription>Largest spend first.</CardDescription>
            </CardHeader>
            <CardContent>
              {grouped.isPending ? (
                <Skeleton className="h-40" />
              ) : groups.length === 0 ? (
                <p className="text-sm text-muted-foreground">Nothing in this range.</p>
              ) : (
                <Table>
                  <TableHeader>
                    <TableRow>
                      <TableHead>{ENTITY_LABEL[by] ?? by}</TableHead>
                      <TableHead className="text-right">Spend</TableHead>
                      <TableHead className="text-right">Share</TableHead>
                      <TableHead className="text-right">Requests</TableHead>
                      <TableHead className="text-right">Failed</TableHead>
                      <TableHead className="text-right">Tokens</TableHead>
                      <TableHead className="text-right">Latency</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {groups.map((g) => {
                      const id = g[by] == null ? null : String(g[by]);
                      const href = id ? entityHref(by, id) : undefined;
                      return (
                        <TableRow key={id ?? NONE} data-testid={`usage-row-${id ?? "none"}`}>
                          <TableCell className="font-medium">
                            {!id ? (
                              <span className="text-muted-foreground">{label(NONE)}</span>
                            ) : href ? (
                              <Link href={href} className="underline-offset-4 hover:underline">
                                {name(id)}
                              </Link>
                            ) : (
                              <span className="font-mono text-xs">{name(id)}</span>
                            )}
                          </TableCell>
                          <TableCell className="text-right tabular-nums">{money(g.spend)}</TableCell>
                          <TableCell className="text-right tabular-nums text-muted-foreground">{spendTotal ? percent(num(g.spend) / spendTotal) : "—"}</TableCell>
                          <TableCell className="text-right tabular-nums">{count(num(g.requests))}</TableCell>
                          <TableCell className="text-right tabular-nums">{count(num(g.failures))}</TableCell>
                          <TableCell className="text-right tabular-nums">{count(num(g.total_tokens), { compact: true })}</TableCell>
                          <TableCell className="text-right tabular-nums">{g.avg_latency_ms == null ? "—" : `${count(Math.round(num(g.avg_latency_ms)))} ms`}</TableCell>
                        </TableRow>
                      );
                    })}
                  </TableBody>
                </Table>
              )}
            </CardContent>
          </Card>
        </>
      )}
    </>
  );
}

export default function UsagePage() {
  return (
    <Suspense fallback={<Skeleton className="h-96" />}>
      <Usage />
    </Suspense>
  );
}
