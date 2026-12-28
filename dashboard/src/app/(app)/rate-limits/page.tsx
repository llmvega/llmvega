"use client";

import { keepPreviousData, useQuery, useQueryClient } from "@tanstack/react-query";
import { EllipsisIcon, PencilIcon, PlusIcon, Trash2Icon } from "lucide-react";
import { useState } from "react";
import { useConfirm } from "@/components/confirm";
import { describeLimit, LimitForm } from "@/components/limits/limit-form";
import { LimitSubject } from "@/components/limits/limit-subject";
import { LimitUse } from "@/components/limits/limit-use";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { ENTITY_LABEL, ENTITY_TYPES } from "@/lib/entities";

type RateLimit = Schemas["RateLimit"];

const KIND: Record<string, string> = { guaranteed: "Firm", best_effort: "Soft", dynamic: "Shared" };

export default function RateLimitsPage() {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [kind, setKind] = useState("all");
  const [cursors, setCursors] = useState<(string | undefined)[]>([undefined]);
  const [editing, setEditing] = useState<RateLimit | "new" | null>(null);
  const cursor = cursors[cursors.length - 1];
  const limits = useQuery({
    queryKey: ["rate-limits", "list", kind, cursor],
    queryFn: () =>
      data(
        api.GET("/admin/v1/rate_limits", {
          params: { query: { limit: "50", ...(kind === "all" ? {} : { kind }), ...(cursor ? { cursor } : {}) } },
        }),
      ),
    placeholderData: keepPreviousData,
  });
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["rate-limits"] });
  const write = can("rate_limits:write");
  const rows = limits.data?.data ?? [];

  return (
    <>
      <PageHeader
        title="Rate limits"
        description="How fast keys, people, teams, projects, organizations, customers and tags may go, with what each is using now."
        actions={
          write && (
            <Button onClick={() => setEditing("new")}>
              <PlusIcon /> Set a limit
            </Button>
          )
        }
      />
      <Select
        value={kind}
        onValueChange={(v) => {
          setKind(v);
          setCursors([undefined]);
        }}
      >
        <SelectTrigger className="w-64" aria-label="Show limits on">
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          <SelectItem value="all">On anything</SelectItem>
          {ENTITY_TYPES.map((t) => (
            <SelectItem key={t} value={t}>
              {ENTITY_LABEL[t]}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
      {limits.error ? (
        <ErrorState error={limits.error} retry={() => limits.refetch()} />
      ) : limits.isPending ? (
        <Skeleton className="h-60" />
      ) : rows.length === 0 ? (
        <EmptyState title={kind === "all" ? "No rate limits yet" : "No limits on that kind"} action={write && <Button onClick={() => setEditing("new")}><PlusIcon /> Set a limit</Button>}>
          Limits apply on every level at once: a request goes through only if everything it belongs to has room.
        </EmptyState>
      ) : (
        <div className="rounded-lg border">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>On</TableHead>
                <TableHead>Model</TableHead>
                <TableHead>Limit</TableHead>
                <TableHead>In use now</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((l) => (
                <TableRow key={l.id} data-testid={`limit-${l.id}`}>
                  <TableCell>
                    <LimitSubject limit={l} />
                  </TableCell>
                  <TableCell className="text-muted-foreground">{l.model || "Every model"}</TableCell>
                  <TableCell>
                    <div>{describeLimit(l)}</div>
                    <Badge variant="outline" className="mt-1">
                      {KIND[l.limit_type] ?? l.limit_type}
                      {l.limit_type === "dynamic" ? `, weight ${l.priority_weight}` : ""}
                    </Badge>
                  </TableCell>
                  <TableCell>
                    <LimitUse limit={l} label={describeLimit(l)} />
                  </TableCell>
                  <TableCell className="text-right">
                    {write && (
                      <DropdownMenu>
                        <DropdownMenuTrigger asChild>
                          <Button variant="ghost" size="icon" aria-label="Actions for this limit">
                            <EllipsisIcon />
                          </Button>
                        </DropdownMenuTrigger>
                        <DropdownMenuContent align="end">
                          <DropdownMenuItem onSelect={() => setEditing(l)}>
                            <PencilIcon /> Edit
                          </DropdownMenuItem>
                          <DropdownMenuSeparator />
                          <DropdownMenuItem
                            variant="destructive"
                            onSelect={() =>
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
                            <Trash2Icon /> Remove
                          </DropdownMenuItem>
                        </DropdownMenuContent>
                      </DropdownMenu>
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}
      {limits.data && (cursors.length > 1 || limits.data.has_more) && (
        <div className="flex justify-end gap-2">
          <Button variant="outline" size="sm" disabled={cursors.length === 1} onClick={() => setCursors((c) => c.slice(0, -1))}>
            Previous
          </Button>
          <Button variant="outline" size="sm" disabled={!limits.data.has_more} onClick={() => setCursors((c) => [...c, limits.data.next_cursor ?? undefined])}>
            Next
          </Button>
        </div>
      )}
      <Dialog open={editing !== null} onOpenChange={(open) => !open && setEditing(null)}>
        {editing && (
          <DialogContent className="sm:max-w-2xl">
            <DialogHeader>
              <DialogTitle>{editing === "new" ? "Set a limit" : "Edit the limit"}</DialogTitle>
              <DialogDescription>Every instance follows it from the next request.</DialogDescription>
            </DialogHeader>
            <LimitForm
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
    </>
  );
}
