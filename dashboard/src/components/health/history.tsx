"use client";

import { useQuery } from "@tanstack/react-query";
import { HistoryIcon } from "lucide-react";
import { useState } from "react";
import { ErrorState } from "@/components/states";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { count, dateTime, percent } from "@/lib/format";
import { millis } from "@/lib/requests";

const WINDOWS = [
  { hours: "1", label: "Last hour" },
  { hours: "24", label: "Last 24 hours" },
  { hours: "168", label: "Last 7 days" },
] as const;

/** How many checks the list shows; the strip and the totals count them all. */
const SHOWN = 50;

/** A deployment's health checks, kept a week, from every instance. */
export function HealthHistory({ deployment, label }: { deployment: string; label: string }) {
  const [open, setOpen] = useState(false);
  const [hours, setHours] = useState<string>("24");
  const history = useQuery({
    queryKey: ["health-history", deployment, hours],
    queryFn: () => data(api.GET("/admin/v1/deployments/health/history", { params: { query: { deployment, hours } } })),
    enabled: open,
  });
  const h = history.data;
  // Oldest first, so the strip reads left to right.
  const strip = h ? [...h.data].reverse() : [];
  return (
    <>
      <Button size="sm" variant="ghost" onClick={() => setOpen(true)} aria-label={`History of ${label}`}>
        <HistoryIcon /> History
      </Button>
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent className="sm:max-w-2xl">
          <DialogHeader>
            <DialogTitle>Health checks of {label}</DialogTitle>
            <DialogDescription>Every check any instance ran, kept for a week. Newest first.</DialogDescription>
          </DialogHeader>
          <div className="flex flex-wrap items-center justify-between gap-2">
            <Select value={hours} onValueChange={setHours}>
              <SelectTrigger className="w-40" aria-label="Over">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {WINDOWS.map((w) => (
                  <SelectItem key={w.hours} value={w.hours}>
                    {w.label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
            {h && (
              <p className="text-sm" data-testid="history-summary">
                {h.checks === 0
                  ? "No checks in this time."
                  : `${count(h.checks)} ${h.checks === 1 ? "check" : "checks"}, ${count(h.failures)} failed · ${percent((h.checks - h.failures) / h.checks)} passed`}
              </p>
            )}
          </div>
          {history.error ? (
            <ErrorState error={history.error} retry={() => history.refetch()} />
          ) : history.isPending ? (
            <Skeleton className="h-40" />
          ) : h && h.checks > 0 ? (
            <>
              <div className="flex h-6 items-stretch gap-px overflow-hidden rounded" role="img" aria-label={`${h.checks - h.failures} passed, ${h.failures} failed, oldest first`}>
                {strip.map((c, i) => (
                  <div key={i} className={`min-w-0.5 flex-1 ${c.healthy ? "bg-success" : "bg-destructive"}`} title={`${dateTime(c.checked_at)}: ${c.healthy ? "passed" : "failed"}`} />
                ))}
              </div>
              <div className="max-h-80 overflow-y-auto">
                <Table>
                  <TableHeader>
                    <TableRow>
                      <TableHead>When</TableHead>
                      <TableHead>Result</TableHead>
                      <TableHead className="text-right">Latency</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {h.data.slice(0, SHOWN).map((c, i) => (
                      <TableRow key={i} data-testid="history-check">
                        <TableCell className="text-sm">{dateTime(c.checked_at)}</TableCell>
                        <TableCell className="text-sm">
                          <span className={c.healthy ? "" : "text-destructive"}>{c.healthy ? "Passed" : "Failed"}</span>
                          {c.error && <div className="max-w-80 truncate text-xs text-destructive" title={c.error}>{c.error}</div>}
                        </TableCell>
                        <TableCell className="text-right tabular-nums">{millis(c.latency_ms)}</TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
                {h.data.length > SHOWN && <p className="pt-2 text-xs text-muted-foreground">The newest {SHOWN} of {count(h.data.length)} are listed.</p>}
              </div>
            </>
          ) : null}
        </DialogContent>
      </Dialog>
    </>
  );
}
