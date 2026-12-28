"use client";

import { keepPreviousData, useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, RotateCcwIcon } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { CachePolicies } from "@/components/cache/cache-policies";
import { CacheSettingsForm } from "@/components/cache/settings-form";
import { useConfirm } from "@/components/confirm";
import { Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { describeBackend, type CacheView } from "@/lib/cache";
import { count, dateTime, money, percent } from "@/lib/format";
import { windowStart, WINDOWS, type LogWindow } from "@/lib/requests";

const REPORT_WINDOWS = WINDOWS.filter((w) => w.value !== "all");

export default function CachingPage() {
  const { can, canAt } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [window, setWindow] = useState<Exclude<LogWindow, "all">>("24h");
  const [checking, setChecking] = useState(false);
  const [checked, setChecked] = useState<string | null>(null);
  const [keys, setKeys] = useState<string[]>([]);
  const [team, setTeam] = useState("");
  const admin = canAt("cache:read", { type: "instance" });
  const writes = canAt("cache:write", { type: "instance" });
  const settings = useQuery({
    queryKey: ["cache-settings"],
    queryFn: async () => (await data(api.GET("/admin/v1/cache/settings"))) as unknown as CacheView,
    enabled: admin,
  });
  const view = settings.data;
  const from = windowStart(window);
  const report = useQuery({
    queryKey: ["cache-report", window],
    queryFn: () => data(api.GET("/admin/v1/metrics/cache", { params: { query: { ...(from ? { from } : {}) } } })),
    enabled: can("requests:read"),
    placeholderData: keepPreviousData,
  });
  const info = useQuery({
    queryKey: ["cache-redis-info"],
    queryFn: async () => (await data(api.GET("/admin/v1/cache/redis/info"))) as unknown as Record<string, string | number>,
    enabled: admin && view?.enabled === true && view.backend === "redis",
    retry: false,
  });
  const teams = useQuery({
    queryKey: ["teams", "all"],
    queryFn: () => data(api.GET("/admin/v1/teams", { params: { query: { limit: "200" } } })),
    enabled: can("cache:write") && can("teams:read"),
  });
  const rows = report.data?.data ?? [];
  const totals = rows.reduce((t, r) => ({ requests: t.requests + r.requests, hits: t.hits + r.hits, tokens: t.tokens + r.saved_tokens, cost: t.cost + Number(r.saved_cost ?? 0) }), { requests: 0, hits: 0, tokens: 0, cost: 0 });

  async function check() {
    setChecking(true);
    setChecked(null);
    try {
      const r = (await data(api.POST("/admin/v1/cache/settings/test", { body: undefined }))) as unknown as { backend: string; ok: boolean; elapsed_ms: number };
      setChecked(r.ok ? `Working: an entry was written, read back and removed in ${r.elapsed_ms.toFixed(1)} ms.` : "It answered, but what was read back was not what was written.");
    } catch (e) {
      setChecked(e instanceof Error ? `Not working: ${e.message}` : "Not working.");
    } finally {
      setChecking(false);
    }
  }

  const remove = (what: string, body: { keys: string[] } | { namespace: string }) =>
    confirm({
      title: `Throw away ${what}?`,
      body: "Requests that would have been answered from them call a model again, and are paid for.",
      confirm: "Throw away",
      destructive: true,
      action: async () => {
        const r = (await data(api.POST("/admin/v1/cache/delete", { body }))) as unknown as { removed: number };
        toast.success(`${count(r.removed)} ${r.removed === 1 ? "answer" : "answers"} thrown away`);
        setKeys([]);
      },
    });

  return (
    <>
      <PageHeader title="Caching" description="Answers to identical requests, given again without calling a model: what is kept, where, for whom, and what it has saved." />

      {admin &&
        (settings.error ? (
          <ErrorState error={settings.error} retry={() => settings.refetch()} />
        ) : !view ? (
          <Skeleton className="h-32" />
        ) : (
          <Card>
            <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-4">
              <div className="grid gap-1.5">
                <CardTitle data-testid="cache-backend">{describeBackend(view)}</CardTitle>
                <CardDescription data-testid="cache-source">
                  {view.source === "runtime" ? (
                    <>
                      <Badge variant="secondary">Changed here</Badge> {view.updated_at ? `on ${dateTime(view.updated_at)}` : ""} {view.updated_by ? `by ${view.updated_by}` : ""}, in place of the configuration file&apos;s.
                    </>
                  ) : (
                    <>
                      <Badge variant="outline">Configuration file</Badge> As the configuration file sets it.
                    </>
                  )}
                </CardDescription>
              </div>
              <div className="flex flex-wrap gap-2">
                {view.enabled && (
                  <Button variant="outline" onClick={check} disabled={checking}>
                    {checking && <LoaderCircleIcon className="animate-spin" />} Check it works
                  </Button>
                )}
                {writes && view.source === "runtime" && (
                  <Button
                    variant="outline"
                    onClick={() =>
                      confirm({
                        title: "Go back to the configuration file's cache?",
                        body: "Every instance opens the file's cache from now. Answers kept in the one in use stay there.",
                        confirm: "Go back",
                        done: "Back to the configuration file's cache",
                        action: async () => {
                          await data(api.DELETE("/admin/v1/cache/settings"));
                          await queryClient.invalidateQueries({ queryKey: ["cache-settings"] });
                        },
                      })
                    }
                  >
                    <RotateCcwIcon /> Use the file&apos;s settings
                  </Button>
                )}
              </div>
            </CardHeader>
            {view.enabled && (
              <CardContent className="grid gap-3">
                <p className="text-sm" aria-live="polite" data-testid="cache-check">
                  {checked}
                </p>
                <dl className="grid grid-cols-[minmax(10rem,auto)_1fr] gap-x-6 gap-y-2 text-sm">
                  <dt className="text-muted-foreground">Which requests</dt>
                  <dd>{view.mode === "default_off" ? "Only those that ask" : "All, unless they ask not to be"}</dd>
                  <dt className="text-muted-foreground">Kept for</dt>
                  <dd>{count(view.ttl_secs)} seconds, at most {count(view.max_ttl_secs)} when asked</dd>
                  <dt className="text-muted-foreground">Calls cached</dt>
                  <dd>{view.call_types?.join(", ")}</dd>
                  <dt className="text-muted-foreground">Between tenants</dt>
                  <dd>{view.shared_namespace ? "Shared" : "Kept apart"}</dd>
                  <dt className="text-muted-foreground">Encrypted</dt>
                  <dd>{view.encrypt ? "Yes" : "No"}</dd>
                </dl>
                {info.data && (
                  <details className="text-sm">
                    <summary className="cursor-pointer text-muted-foreground">What Redis says</summary>
                    <dl className="mt-2 grid grid-cols-[minmax(10rem,auto)_1fr] gap-x-6 gap-y-1">
                      {Object.entries(info.data).map(([k, v]) => (
                        <div key={k} className="contents">
                          <dt className="font-mono text-xs text-muted-foreground">{k}</dt>
                          <dd className="font-mono text-xs">{String(v)}</dd>
                        </div>
                      ))}
                    </dl>
                  </details>
                )}
              </CardContent>
            )}
          </Card>
        ))}

      {can("requests:read") && (
        <Card>
          <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-4">
            <div className="grid gap-1.5">
              <CardTitle>What it saved</CardTitle>
              <CardDescription>
                {rows.length ? `${count(totals.hits)} of ${count(totals.requests)} requests answered from the cache, sparing ${count(totals.tokens)} tokens and ${money(totals.cost)}.` : "From the requests you may see."}
              </CardDescription>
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
              <Skeleton className="h-24" />
            ) : rows.length === 0 ? (
              <p className="text-sm text-muted-foreground">No successful requests in this time.</p>
            ) : (
              <Table aria-label="By model">
                <TableHeader>
                  <TableRow>
                    <TableHead>Model</TableHead>
                    <TableHead className="text-right">Requests</TableHead>
                    <TableHead className="text-right">From the cache</TableHead>
                    <TableHead className="text-right">Hit rate</TableHead>
                    <TableHead className="text-right">Tokens spared</TableHead>
                    <TableHead className="text-right">Cost spared</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {rows.map((r) => (
                    <TableRow key={r.model_group ?? "—"}>
                      <TableCell>{r.model_group ?? "—"}</TableCell>
                      <TableCell className="text-right">{count(r.requests)}</TableCell>
                      <TableCell className="text-right">{count(r.hits)}</TableCell>
                      <TableCell className="text-right">{percent(r.hit_rate)}</TableCell>
                      <TableCell className="text-right">{count(r.saved_tokens)}</TableCell>
                      <TableCell className="text-right">{money(r.saved_cost)}</TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            )}
          </CardContent>
        </Card>
      )}

      <CachePolicies />

      {can("cache:write") && (
        <Card>
          <CardHeader>
            <CardTitle>Throw answers away</CardTitle>
            <CardDescription>When a kept answer is wrong or out of date. Each answer&apos;s key is in the x-llmvega-cache-key header of the response it came with.</CardDescription>
          </CardHeader>
          <CardContent className="grid gap-6">
            <div className="grid gap-2">
              <Field id="d-keys" label="By key">
                <ListInput id="d-keys" value={keys} onChange={setKeys} placeholder="Paste keys" />
              </Field>
              <Button variant="outline" className="w-fit" disabled={keys.length === 0} onClick={() => remove(keys.length === 1 ? "this answer" : `these ${keys.length} answers`, { keys })}>
                Throw these away
              </Button>
            </div>
            {(teams.data?.data.length ?? 0) > 0 && (
              <div className="flex flex-wrap items-end gap-2">
                <Field id="d-team" label="Everything kept for a team">
                  <Select value={team} onValueChange={setTeam}>
                    <SelectTrigger id="d-team" className="w-64">
                      <SelectValue placeholder="Choose a team" />
                    </SelectTrigger>
                    <SelectContent>
                      {teams.data!.data.map((t) => (
                        <SelectItem key={t.id} value={t.id}>
                          {t.name}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </Field>
                <Button variant="outline" disabled={!team} onClick={() => remove(`everything kept for ${teams.data!.data.find((t) => t.id === team)?.name ?? "the team"}`, { namespace: `team-${team}` })}>
                  Throw it away
                </Button>
              </div>
            )}
            {writes && view?.enabled && (
              <div>
                <Button
                  variant="destructive"
                  onClick={() =>
                    confirm({
                      title: "Throw away every kept answer?",
                      body: "Everything in the cache, for every tenant. Requests call models again until it fills up.",
                      confirm: "Throw everything away",
                      destructive: true,
                      action: async () => {
                        const r = (await data(api.POST("/admin/v1/cache/flushall", {}))) as unknown as { removed: number };
                        toast.success(`${count(r.removed)} answers thrown away`);
                      },
                    })
                  }
                >
                  Throw everything away
                </Button>
              </div>
            )}
          </CardContent>
        </Card>
      )}

      {writes && view && (
        <Card>
          <CardHeader>
            <CardTitle>Change how it is set up</CardTitle>
            <CardDescription>Saving opens the cache it describes and writes, reads back and removes an entry first; every instance then uses it. Credentials are kept encrypted and never shown again.</CardDescription>
          </CardHeader>
          <CardContent>
            <CacheSettingsForm
              key={`${view.source}-${view.updated_at ?? ""}`}
              view={view}
              onSaved={(next) => {
                queryClient.setQueryData(["cache-settings"], next);
                void queryClient.invalidateQueries({ queryKey: ["cache-settings"] });
              }}
            />
          </CardContent>
        </Card>
      )}
      {dialog}
    </>
  );
}
