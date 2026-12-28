"use client";

import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { XIcon } from "lucide-react";
import Link from "next/link";
import { useRouter, useSearchParams } from "next/navigation";
import { Suspense, useState } from "react";
import { useAuditNames } from "@/components/audit/audit-names";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { ACTION_FAMILIES, changes, OBJECT_TYPES } from "@/lib/audit";
import { dateTime, relative } from "@/lib/format";
import { isWindow, windowStart, WINDOWS, type LogWindow } from "@/lib/requests";

const ANY = "any";

/** Filters only reached through links from other pages: what one thing went through, or what one person did. */
const LINKED = ["object_id", "actor_id"] as const;

function Audit() {
  const router = useRouter();
  const params = useSearchParams();
  const requested = params.get("window");
  const window: LogWindow = isWindow(requested) ? requested : "all";
  const objectType = params.get("object_type") ?? "";
  const action = params.get("action") ?? "";
  const linked = LINKED.map((name) => [name, params.get(name) ?? ""] as const).filter(([, v]) => v);
  const view = params.toString();
  const [paging, setPaging] = useState<{ view: string; before: (number | undefined)[] }>({ view, before: [undefined] });
  const before = paging.view === view ? paging.before : [undefined];
  const beforeId = before[before.length - 1];
  const from = windowStart(window);

  const audit = useQuery({
    queryKey: ["audit", view, beforeId ?? null],
    queryFn: () =>
      data(
        api.GET("/admin/v1/audit", {
          params: {
            query: {
              limit: "50",
              ...(objectType ? { object_type: objectType } : {}),
              ...(action ? { action } : {}),
              ...Object.fromEntries(linked),
              ...(from ? { from } : {}),
              ...(beforeId ? { before_id: String(beforeId) } : {}),
            },
          },
        }),
      ),
    placeholderData: keepPreviousData,
  });
  const rows = audit.data?.data ?? [];
  const names = useAuditNames(rows);

  const setParam = (name: string, value: string | null) => {
    const q = new URLSearchParams(params);
    if (value) q.set(name, value);
    else q.delete(name);
    const s = q.toString();
    router.replace(s ? `/audit?${s}` : "/audit");
  };

  return (
    <>
      <PageHeader title="Audit log" description="Every change made through the API or this dashboard: who made it, when, and what it changed." />
      <div className="flex flex-wrap items-end gap-4" role="group" aria-label="Filters">
        <div className="grid gap-1.5">
          <Label htmlFor="a-window">When</Label>
          <Select value={window} onValueChange={(v) => setParam("window", v === "all" ? null : v)}>
            <SelectTrigger id="a-window" className="w-44">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {WINDOWS.map((w) => (
                <SelectItem key={w.value} value={w.value}>
                  {w.label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
        <div className="grid gap-1.5">
          <Label htmlFor="a-action">What was done</Label>
          <Select value={action || ANY} onValueChange={(v) => setParam("action", v === ANY ? null : v)}>
            <SelectTrigger id="a-action" className="w-60">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value={ANY}>Anything</SelectItem>
              {ACTION_FAMILIES.map((a) => (
                <SelectItem key={a.value} value={a.value}>
                  {a.label}
                </SelectItem>
              ))}
              {action && !ACTION_FAMILIES.some((a) => a.value === action) && <SelectItem value={action}>{action}</SelectItem>}
            </SelectContent>
          </Select>
        </div>
        <div className="grid gap-1.5">
          <Label htmlFor="a-type">To what</Label>
          <Select value={objectType || ANY} onValueChange={(v) => setParam("object_type", v === ANY ? null : v)}>
            <SelectTrigger id="a-type" className="w-52">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value={ANY}>Anything</SelectItem>
              {Object.entries(OBJECT_TYPES).map(([value, label]) => (
                <SelectItem key={value} value={value}>
                  {label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
      </div>
      {linked.length > 0 && (
        <div className="flex flex-wrap gap-2" aria-label="Filters in use">
          {linked.map(([name, value]) => {
            // Named from an entry that has it, which also says what kind of thing it is.
            const actor = rows.find((r) => r.actor_id === value);
            const object = rows.find((r) => r.object_id === value);
            const label = name === "actor_id" ? `Done by ${actor ? names.actor(actor) : value}` : `About ${object ? names.object(object) : value}`;
            return (
              <Badge key={name} variant="secondary" className="gap-1">
                {label}
                <button type="button" aria-label={`Remove the filter ${label}`} onClick={() => setParam(name, null)} className="rounded-sm hover:text-destructive">
                  <XIcon />
                </button>
              </Badge>
            );
          })}
        </div>
      )}
      {audit.error ? (
        <ErrorState error={audit.error} retry={() => audit.refetch()} />
      ) : audit.isPending ? (
        <Skeleton className="h-80" />
      ) : rows.length === 0 ? (
        <EmptyState title="No changes here">{view ? "None match: widen the time or take off a filter." : "Changes appear here as they are made."}</EmptyState>
      ) : (
        <div className="rounded-lg border">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>When</TableHead>
                <TableHead>Who</TableHead>
                <TableHead>Did</TableHead>
                <TableHead>To</TableHead>
                <TableHead>Changed</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((e) => {
                const changed = changes(e.before, e.after).map((c) => c.field || "its value");
                return (
                  <TableRow key={e.id} data-testid={`audit-${e.id}`}>
                    <TableCell className="whitespace-nowrap">
                      <Link href={`/audit/${e.id}`} className="underline-offset-4 hover:underline" title={dateTime(e.at)}>
                        {relative(e.at)}
                      </Link>
                    </TableCell>
                    <TableCell>{names.actor(e)}</TableCell>
                    <TableCell className="font-mono text-xs">{e.action}</TableCell>
                    <TableCell>{names.object(e)}</TableCell>
                    <TableCell className="max-w-72 truncate text-muted-foreground" title={changed.join(", ")}>
                      {e.before == null && e.after != null ? "Made" : e.after == null && e.before != null ? "Removed" : changed.length ? changed.join(", ") : "—"}
                    </TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        </div>
      )}
      {audit.data && (before.length > 1 || audit.data.has_more) && (
        <div className="flex justify-end gap-2">
          <Button variant="outline" size="sm" disabled={before.length === 1} onClick={() => setPaging({ view, before: before.slice(0, -1) })}>
            Newer
          </Button>
          <Button
            variant="outline"
            size="sm"
            disabled={!audit.data.has_more}
            onClick={() => setPaging({ view, before: [...before, audit.data.next_before_id ?? undefined] })}
          >
            Older
          </Button>
        </div>
      )}
    </>
  );
}

export default function AuditPage() {
  return (
    <Suspense fallback={<Skeleton className="h-80" />}>
      <Audit />
    </Suspense>
  );
}
