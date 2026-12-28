"use client";

import Link from "next/link";
import { Badge } from "@/components/ui/badge";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { useNames } from "@/lib/entities";
import { count, dateTime, money, relative } from "@/lib/format";
import { durationMs, millis, OUTCOMES, type RequestLog } from "@/lib/requests";

/** How a request ended, as a badge with its HTTP status. */
export function Outcome({ r }: { r: Pick<RequestLog, "status" | "http_status" | "cache_hit"> }) {
  const variant = r.status === "success" ? "success" : r.status === "error" ? "destructive" : "warning";
  return (
    <span className="inline-flex flex-wrap items-center gap-1">
      <Badge variant={variant}>
        {OUTCOMES[r.status] ?? r.status} · {r.http_status}
      </Badge>
      {r.cache_hit && <Badge variant="outline">Cached</Badge>}
    </span>
  );
}

/** Recorded requests, newest first, each opening its own page. */
export function RequestTable({ rows }: { rows: RequestLog[] }) {
  const keyName = useNames(
    "key",
    rows.map((r) => r.api_key_id),
  );
  return (
    <div className="rounded-lg border">
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>When</TableHead>
            <TableHead>Outcome</TableHead>
            <TableHead>Model</TableHead>
            <TableHead>Key</TableHead>
            <TableHead className="text-right">Tokens in · out</TableHead>
            <TableHead className="text-right">Cost</TableHead>
            <TableHead className="text-right">Took</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {rows.map((r) => (
            <TableRow key={r.request_id} data-testid={`request-${r.request_id}`}>
              <TableCell className="whitespace-nowrap">
                <Link href={`/logs/${r.request_id}`} className="underline-offset-4 hover:underline" title={dateTime(r.started_at)}>
                  {relative(r.started_at)}
                </Link>
              </TableCell>
              <TableCell>
                <Outcome r={r} />
                {r.error_code && <div className="mt-1 font-mono text-xs text-muted-foreground">{r.error_code}</div>}
              </TableCell>
              <TableCell>
                <div className="font-medium">{r.requested_model ?? r.model_group ?? "—"}</div>
                {r.deployment_id && r.deployment_id !== r.requested_model && <div className="text-xs text-muted-foreground">{r.deployment_id}</div>}
              </TableCell>
              <TableCell className="text-muted-foreground">{r.api_key_id ? keyName(r.api_key_id) : "—"}</TableCell>
              <TableCell className="text-right tabular-nums">
                {count(r.prompt_tokens)} · {count(r.completion_tokens)}
                {r.usage_estimated && <span title="Estimated: the provider did not report it">*</span>}
              </TableCell>
              <TableCell className="text-right tabular-nums">{r.cost == null ? "—" : money(r.cost)}</TableCell>
              <TableCell className="text-right tabular-nums">{millis(durationMs(r))}</TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </div>
  );
}
