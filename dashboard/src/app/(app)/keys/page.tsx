"use client";

import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { BanIcon, CircleCheckIcon, EllipsisIcon, PlusIcon, RotateCwIcon, SearchIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useState } from "react";
import { toast } from "sonner";
import { KeyActionDialog, type KeyAction } from "@/components/keys/key-actions";
import { createBody, emptyValues, KeyForm, type KeyFormValues } from "@/components/keys/key-form";
import { displayName, masked, STATUS_BADGE, statusOf, type ApiKey } from "@/components/keys/status";
import { SecretReveal } from "@/components/secret-reveal";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { ScopeNote } from "@/components/shell/scope-note";
import { useSession } from "@/lib/api/session";
import { dateTime, relative } from "@/lib/format";

const PAGE = 25;
const SORTS = {
  "created_at:desc": "Newest first",
  "created_at:asc": "Oldest first",
  "name:asc": "Name",
  "last_used_at:desc": "Recently used",
  "expires_at:asc": "Expiring soonest",
} as const;
type Sort = keyof typeof SORTS;

function useKeys(filters: { search: string; includeDeleted: boolean; sort: Sort; cursor?: string }) {
  const [sort, order] = filters.sort.split(":") as [string, string];
  const search = filters.search.trim();
  // The API finds a key by its exact name, or by the prefix shown for it (sk-lv-…).
  const byPrefix = search.startsWith("sk-");
  return useQuery({
    queryKey: ["keys", "list", filters],
    queryFn: () =>
      data(
        api.GET("/admin/v1/keys", {
          params: {
            query: {
              sort,
              order,
              limit: String(PAGE),
              ...(filters.cursor ? { cursor: filters.cursor } : {}),
              ...(filters.includeDeleted ? { include_deleted: "true" } : {}),
              ...(search ? (byPrefix ? { prefix: search.replace(/….*$/, "") } : { q: search.trim() }) : {}),
            },
          },
        }),
      ),
    placeholderData: keepPreviousData,
  });
}

export default function KeysPage() {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const [search, setSearch] = useState("");
  const [applied, setApplied] = useState("");
  const [includeDeleted, setIncludeDeleted] = useState(false);
  const [sort, setSort] = useState<Sort>("created_at:desc");
  // Cursors of the pages before this one, for going back.
  const [cursors, setCursors] = useState<(string | undefined)[]>([undefined]);
  const cursor = cursors[cursors.length - 1];
  const keys = useKeys({ search: applied, includeDeleted, sort, cursor });

  const [creating, setCreating] = useState(false);
  const [secret, setSecret] = useState<string | null>(null);
  const [acting, setActing] = useState<{ key: ApiKey; action: KeyAction } | null>(null);

  const resetPaging = () => setCursors([undefined]);

  const create = useMutation({
    mutationFn: (values: KeyFormValues) => data(api.POST("/admin/v1/keys", { body: createBody(values) })),
    onSuccess: (made) => {
      queryClient.invalidateQueries({ queryKey: ["keys"] });
      setCreating(false);
      setSecret(made.key);
    },
  });

  return (
    <>
      <PageHeader
        title="Keys"
        description="Virtual keys that applications use to call models through this gateway."
        actions={
          <Button onClick={() => setCreating(true)}>
            <PlusIcon /> Create a key
          </Button>
        }
      />
      <ScopeNote permission="keys:read" what="keys" own />

      <div className="flex flex-wrap items-end gap-3">
        <form
          className="flex min-w-64 flex-1 gap-2"
          role="search"
          onSubmit={(e) => {
            e.preventDefault();
            setApplied(search);
            resetPaging();
          }}
        >
          <div className="relative flex-1">
            <SearchIcon className="pointer-events-none absolute top-2.5 left-2.5 size-4 text-muted-foreground" aria-hidden />
            <Input
              aria-label="Find a key by part of its name, or by the prefix shown for it"
              placeholder="Part of its name, or sk-lv-… prefix"
              className="pl-8"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
            />
          </div>
          <Button type="submit" variant="secondary">
            Find
          </Button>
          {applied && (
            <Button
              type="button"
              variant="ghost"
              onClick={() => {
                setSearch("");
                setApplied("");
                resetPaging();
              }}
            >
              Clear
            </Button>
          )}
        </form>
        <div className="flex items-center gap-2">
          <Label htmlFor="sort" className="text-muted-foreground">
            Sort
          </Label>
          <Select
            value={sort}
            onValueChange={(v) => {
              setSort(v as Sort);
              resetPaging();
            }}
          >
            <SelectTrigger id="sort" className="w-44">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {Object.entries(SORTS).map(([value, label]) => (
                <SelectItem key={value} value={value}>
                  {label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
        <div className="flex h-9 items-center gap-2">
          <Checkbox
            id="deleted"
            checked={includeDeleted}
            onCheckedChange={(v) => {
              setIncludeDeleted(v === true);
              resetPaging();
            }}
          />
          <Label htmlFor="deleted">Show deleted keys</Label>
        </div>
      </div>

      {keys.error ? (
        <ErrorState error={keys.error} retry={() => keys.refetch()} />
      ) : keys.isPending ? (
        <Skeleton className="h-72" />
      ) : keys.data.data.length === 0 ? (
        <EmptyState
          title={applied ? "No key matches" : "No keys yet"}
          action={
            !applied && (
              <Button onClick={() => setCreating(true)}>
                <PlusIcon /> Create a key
              </Button>
            )
          }
        >
          {applied ? "Try part of its name, in any case; a prefix starts with sk-." : "Create a key for each application that calls models through the gateway."}
        </EmptyState>
      ) : (
        <div className={keys.isFetching ? "opacity-70 transition-opacity" : undefined}>
          <div className="rounded-lg border">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Name</TableHead>
                  <TableHead>Key</TableHead>
                  <TableHead>Status</TableHead>
                  <TableHead>Models</TableHead>
                  <TableHead>Last used</TableHead>
                  <TableHead>Expires</TableHead>
                  <TableHead>
                    <span className="sr-only">Actions</span>
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {keys.data.data.map((key) => {
                  const status = statusOf(key);
                  return (
                    <TableRow key={key.id}>
                      <TableCell className="max-w-56 truncate font-medium">
                        <Link href={`/keys/${key.id}`} className="underline-offset-4 hover:underline">
                          {displayName(key)}
                        </Link>
                      </TableCell>
                      <TableCell className="font-mono text-xs text-muted-foreground">{masked(key)}</TableCell>
                      <TableCell>
                        <Badge variant={STATUS_BADGE[status].variant}>{STATUS_BADGE[status].label}</Badge>
                      </TableCell>
                      <TableCell className="max-w-56 truncate text-muted-foreground">{key.models.length ? key.models.join(", ") : "All allowed"}</TableCell>
                      <TableCell className="text-muted-foreground" title={dateTime(key.last_used_at)}>
                        {relative(key.last_used_at)}
                      </TableCell>
                      <TableCell className="text-muted-foreground">{key.expires_at ? dateTime(key.expires_at) : "Never"}</TableCell>
                      <TableCell className="text-right">
                        {status !== "deleted" && (
                          <DropdownMenu>
                            <DropdownMenuTrigger asChild>
                              <Button variant="ghost" size="icon" aria-label={`Actions for ${displayName(key)}`}>
                                <EllipsisIcon />
                              </Button>
                            </DropdownMenuTrigger>
                            <DropdownMenuContent align="end">
                              <DropdownMenuItem asChild>
                                <Link href={`/keys/${key.id}`}>View and edit</Link>
                              </DropdownMenuItem>
                              {key.blocked ? (
                                // Owners may block their own keys; unblocking one needs `keys:write`.
                                can("keys:write") && (
                                  <DropdownMenuItem onSelect={() => setActing({ key, action: "unblock" })}>
                                    <CircleCheckIcon /> Unblock
                                  </DropdownMenuItem>
                                )
                              ) : (
                                <DropdownMenuItem onSelect={() => setActing({ key, action: "block" })}>
                                  <BanIcon /> Block
                                </DropdownMenuItem>
                              )}
                              <DropdownMenuItem onSelect={() => setActing({ key, action: "rotate" })}>
                                <RotateCwIcon /> Rotate
                              </DropdownMenuItem>
                              <DropdownMenuSeparator />
                              <DropdownMenuItem variant="destructive" onSelect={() => setActing({ key, action: "delete" })}>
                                <Trash2Icon /> Delete
                              </DropdownMenuItem>
                            </DropdownMenuContent>
                          </DropdownMenu>
                        )}
                      </TableCell>
                    </TableRow>
                  );
                })}
              </TableBody>
            </Table>
          </div>
          <div className="mt-3 flex items-center justify-end gap-2">
            <Button variant="outline" size="sm" disabled={cursors.length === 1} onClick={() => setCursors((c) => c.slice(0, -1))}>
              Previous
            </Button>
            <Button
              variant="outline"
              size="sm"
              disabled={!keys.data.has_more || !keys.data.next_cursor}
              onClick={() => setCursors((c) => [...c, keys.data.next_cursor ?? undefined])}
            >
              Next
            </Button>
          </div>
        </div>
      )}

      <Dialog open={creating} onOpenChange={(open) => !create.isPending && setCreating(open)}>
        <DialogContent className="sm:max-w-2xl">
          <DialogHeader>
            <DialogTitle>Create a key</DialogTitle>
            <DialogDescription>Its secret is shown once, when it is made.</DialogDescription>
          </DialogHeader>
          <KeyForm
            mode="create"
            initial={emptyValues()}
            submitLabel="Create the key"
            onCancel={() => setCreating(false)}
            onSubmit={async (values) => {
              try {
                await create.mutateAsync(values);
              } catch (e) {
                toast.error(e instanceof Error ? e.message : "Could not create the key.");
              }
            }}
          />
        </DialogContent>
      </Dialog>

      <SecretReveal secret={secret} title="Your new key" onDone={() => setSecret(null)} />
      <KeyActionDialog keyRow={acting?.key ?? null} action={acting?.action ?? null} onClose={() => setActing(null)} />
    </>
  );
}
