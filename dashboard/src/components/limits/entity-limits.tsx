"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { PencilIcon, PlusIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useState } from "react";
import { useConfirm } from "@/components/confirm";
import type { Entity } from "@/components/entity-picker";
import { describeLimit, LimitForm } from "@/components/limits/limit-form";
import { LimitUse } from "@/components/limits/limit-use";
import { Meter } from "@/components/meter";
import { ErrorState } from "@/components/states";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { describeWindow, effectiveLimit } from "@/lib/budgets";
import { money, relative } from "@/lib/format";

type RateLimit = Schemas["RateLimit"];

const query = (e: Entity) => ({ entity_type: e.entity_type, entity_id: e.entity_id, ...(e.organization_id ? { organization_id: e.organization_id } : {}) });

/** The budgets and rate limits on one thing, with what each is using, on that thing's own page. */
export function EntityLimits({ entity, what }: { entity: Entity; what: string }) {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [editing, setEditing] = useState<RateLimit | "new" | null>(null);
  const budgets = useQuery({
    queryKey: ["budget-assignments", entity],
    queryFn: () => data(api.GET("/admin/v1/budget_assignments", { params: { query: query(entity) } })),
    enabled: can("budgets:read"),
    refetchInterval: 15_000,
  });
  const limits = useQuery({
    queryKey: ["rate-limits", "of", entity],
    queryFn: () => data(api.GET("/admin/v1/rate_limits", { params: { query: { ...query(entity), limit: "100" } } })),
    enabled: can("rate_limits:read"),
  });
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["rate-limits"] });
  if (!can("budgets:read") && !can("rate_limits:read")) return null;

  return (
    <Card>
      <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-2">
        <div className="space-y-1">
          <CardTitle>Budgets and limits</CardTitle>
          <CardDescription>Those set on {what} itself. Those on what it belongs to apply as well.</CardDescription>
        </div>
        {can("rate_limits:write") && (
          <Button size="sm" variant="outline" onClick={() => setEditing("new")}>
            <PlusIcon /> Set a rate limit
          </Button>
        )}
      </CardHeader>
      <CardContent className="grid gap-6">
        {can("budgets:read") && (
          <section className="grid gap-2" aria-label="Budgets">
            <h3 className="text-sm font-medium">Budgets</h3>
            {budgets.error ? (
              <ErrorState error={budgets.error} retry={() => budgets.refetch()} />
            ) : budgets.isPending ? (
              <Skeleton className="h-12" />
            ) : budgets.data.data.length === 0 ? (
              <p className="text-sm text-muted-foreground">
                None. Apply one from its page under <Link href="/budgets" className="underline underline-offset-4">Budgets</Link>.
              </p>
            ) : (
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>Budget</TableHead>
                    <TableHead>Model</TableHead>
                    <TableHead>Spent in this window</TableHead>
                    <TableHead>Window</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {budgets.data.data.map((a) => {
                    const limit = effectiveLimit(a.budget);
                    const spent = Number(a.spend);
                    return (
                      <TableRow key={a.id}>
                        <TableCell className="font-medium">
                          <Link href={`/budgets/${a.budget.id}`} className="underline-offset-4 hover:underline">
                            {a.budget.name}
                          </Link>
                        </TableCell>
                        <TableCell className="text-muted-foreground">{a.model || "Every model"}</TableCell>
                        <TableCell>
                          <Meter label={`Spend against ${a.budget.name}`} used={spent} limit={limit} text={limit ? `${money(spent)} of ${money(limit)}` : `${money(spent)} spent`} />
                        </TableCell>
                        <TableCell className="text-muted-foreground">
                          {describeWindow(a.budget.duration, a.budget.timezone)}
                          {a.reset_at && <div className="text-xs">starts again {relative(a.reset_at)}</div>}
                        </TableCell>
                      </TableRow>
                    );
                  })}
                </TableBody>
              </Table>
            )}
          </section>
        )}
        {can("rate_limits:read") && (
          <section className="grid gap-2" aria-label="Rate limits">
            <h3 className="text-sm font-medium">Rate limits</h3>
            {limits.error ? (
              <ErrorState error={limits.error} retry={() => limits.refetch()} />
            ) : limits.isPending ? (
              <Skeleton className="h-12" />
            ) : limits.data.data.length === 0 ? (
              <p className="text-sm text-muted-foreground">None.</p>
            ) : (
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>Limit</TableHead>
                    <TableHead>Model</TableHead>
                    <TableHead>In use now</TableHead>
                    <TableHead>
                      <span className="sr-only">Actions</span>
                    </TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {limits.data.data.map((l) => (
                    <TableRow key={l.id}>
                      <TableCell>{describeLimit(l)}</TableCell>
                      <TableCell className="text-muted-foreground">{l.model || "Every model"}</TableCell>
                      <TableCell>
                        <LimitUse limit={l} label={describeLimit(l)} />
                      </TableCell>
                      <TableCell className="text-right whitespace-nowrap">
                        {can("rate_limits:write") && (
                          <>
                            <Button variant="ghost" size="icon" aria-label={`Edit the limit ${describeLimit(l)}`} onClick={() => setEditing(l)}>
                              <PencilIcon />
                            </Button>
                            <Button
                              variant="ghost"
                              size="icon"
                              aria-label={`Remove the limit ${describeLimit(l)}`}
                              onClick={() =>
                                confirm({
                                  title: "Remove this limit?",
                                  body: "It stops applying from the next request, on every instance.",
                                  confirm: "Remove",
                                  destructive: true,
                                  done: "Removed",
                                  action: async () => {
                                    await data(api.DELETE("/admin/v1/rate_limits/{id}", { params: { path: { id: l.id } } }));
                                    refresh();
                                  },
                                })
                              }
                            >
                              <Trash2Icon />
                            </Button>
                          </>
                        )}
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            )}
          </section>
        )}
      </CardContent>
      <Dialog open={editing !== null} onOpenChange={(open) => !open && setEditing(null)}>
        {editing && (
          <DialogContent className="sm:max-w-2xl">
            <DialogHeader>
              <DialogTitle>{editing === "new" ? `Set a rate limit on ${what}` : "Edit the limit"}</DialogTitle>
              <DialogDescription>Every instance follows it from the next request.</DialogDescription>
            </DialogHeader>
            <LimitForm
              entity={entity}
              current={editing === "new" ? undefined : editing}
              onDone={() => {
                setEditing(null);
                refresh();
              }}
            />
          </DialogContent>
        )}
      </Dialog>
      {dialog}
    </Card>
  );
}
