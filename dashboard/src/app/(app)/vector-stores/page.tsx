"use client";

import { useInfiniteQuery, useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PencilIcon, SearchIcon, Trash2Icon, XIcon } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession, type Scope } from "@/lib/api/session";
import { ENTITY_LABEL, useNames } from "@/lib/entities";
import { dateTime, relative } from "@/lib/format";
import { bytes } from "@/lib/tools";

type Store = Schemas["VectorStore"];
interface Hit {
  file_id: string;
  filename: string;
  score: number;
  content: { type: string; text: string }[];
}

/** Who a store belongs to: its project, team or organization, else the person or key that made it. */
function ownerOf(s: Store): [string, string] | null {
  if (s.project_id) return ["project", s.project_id];
  if (s.team_id) return ["team", s.team_id];
  if (s.organization_id) return ["organization", s.organization_id];
  if (s.user_id) return ["user", s.user_id];
  if (s.key_id) return ["key", s.key_id];
  return null;
}

function scopeOf(s: Store): Scope {
  if (s.project_id && s.team_id) return { type: "project", id: s.project_id, team: s.team_id, org: s.organization_id };
  if (s.team_id) return { type: "team", id: s.team_id, org: s.organization_id };
  if (s.organization_id) return { type: "organization", id: s.organization_id };
  return { type: "instance" };
}

function Owner({ store }: { store: Store }) {
  const owner = ownerOf(store);
  const name = useNames(owner?.[0] ?? "", owner ? [owner[1]] : []);
  if (!owner) return <span className="text-muted-foreground">—</span>;
  return (
    <span>
      <span className="text-muted-foreground">{ENTITY_LABEL[owner[0]]}:</span> {name(owner[1])}
    </span>
  );
}

export default function VectorStoresPage() {
  const { canAt, me } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [open, setOpen] = useState<string | null>(null);
  const stores = useInfiniteQuery({
    queryKey: ["vector-stores"],
    initialPageParam: undefined as string | undefined,
    queryFn: ({ pageParam }) => data(api.GET("/admin/v1/vector_stores", { params: { query: { limit: "50", ...(pageParam ? { cursor: pageParam } : {}) } } })),
    getNextPageParam: (last) => (last.has_more ? (last.next_cursor ?? undefined) : undefined),
  });
  const rows = stores.data?.pages.flatMap((p) => p.data) ?? [];
  const writable = (s: Store) => (s.user_id != null && s.user_id === me.user?.id) || canAt("vector_stores:write", scopeOf(s));
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["vector-stores"] });
  const opened = rows.find((s) => s.id === open);

  return (
    <div className="space-y-6">
      <PageHeader
        title="Vector stores"
        description="Files cut into chunks and embedded, made and filled by callers through /v1/vector_stores. Here you see who made each one, what is in it and what a search finds."
      />
      {stores.error ? (
        <ErrorState error={stores.error} retry={() => stores.refetch()} />
      ) : stores.isPending ? (
        <Skeleton className="h-48" />
      ) : rows.length === 0 ? (
        <EmptyState title="No vector stores">Callers make them with POST /v1/vector_stores, or /v1/rag/ingest.</EmptyState>
      ) : (
        <div className="rounded-lg border">
          <Table aria-label="Vector stores">
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>Belongs to</TableHead>
                <TableHead>Files</TableHead>
                <TableHead>Size</TableHead>
                <TableHead>Last used</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((s) => (
                <TableRow key={s.id} data-testid={`store-${s.id}`}>
                  <TableCell>
                    <div className="font-medium">{s.name ?? <span className="text-muted-foreground">Unnamed</span>}</div>
                    <div className="font-mono text-xs text-muted-foreground">{s.id}</div>
                  </TableCell>
                  <TableCell>
                    <Owner store={s} />
                  </TableCell>
                  <TableCell>
                    {s.files_completed}
                    {s.files_in_progress > 0 && <Badge variant="secondary" className="ml-2">{s.files_in_progress} being read</Badge>}
                    {s.files_failed > 0 && <Badge variant="destructive" className="ml-2">{s.files_failed} failed</Badge>}
                  </TableCell>
                  <TableCell>{bytes(s.usage_bytes)}</TableCell>
                  <TableCell className="text-sm text-muted-foreground">
                    {relative(s.last_active_at)}
                    {s.expires_at && <div className="text-xs">Expires {dateTime(s.expires_at)}</div>}
                  </TableCell>
                  <TableCell className="text-right">
                    <div className="flex justify-end gap-1">
                      <Button variant="outline" size="sm" aria-label={`Open ${s.name ?? s.id}`} onClick={() => setOpen(open === s.id ? null : s.id)}>
                        {open === s.id ? "Close" : "Files and search"}
                      </Button>
                      {writable(s) && (
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Delete ${s.name ?? s.id}`}
                          onClick={() =>
                            confirm({
                              title: `Delete ${s.name ?? s.id}?`,
                              body: "Its chunks and embeddings go; the files themselves stay with whoever uploaded them. Requests that search it fail from now on.",
                              confirm: "Delete",
                              destructive: true,
                              done: "Vector store deleted",
                              action: async () => {
                                await data(api.DELETE("/admin/v1/vector_stores/{id}", { params: { path: { id: s.id } } }));
                                if (open === s.id) setOpen(null);
                                await refresh();
                              },
                            })
                          }
                        >
                          <Trash2Icon />
                        </Button>
                      )}
                    </div>
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}
      {stores.hasNextPage && (
        <div className="flex justify-center">
          <Button variant="outline" onClick={() => stores.fetchNextPage()} disabled={stores.isFetchingNextPage}>
            More
          </Button>
        </div>
      )}
      {opened && <StoreDetail key={opened.id} store={opened} canWrite={writable(opened)} onClose={() => setOpen(null)} onChanged={refresh} />}
      {dialog}
    </div>
  );
}

function StoreDetail({ store, canWrite, onClose, onChanged }: { store: Store; canWrite: boolean; onClose: () => void; onChanged: () => void }) {
  const [renaming, setRenaming] = useState(false);
  const [name, setName] = useState(store.name ?? "");
  const files = useQuery({
    queryKey: ["vector-store-files", store.id],
    queryFn: () => data(api.GET("/admin/v1/vector_stores/{id}/files", { params: { path: { id: store.id }, query: { limit: "100" } } })),
  });

  async function rename() {
    try {
      await data(api.PATCH("/admin/v1/vector_stores/{id}", { params: { path: { id: store.id } }, body: { name: name.trim() || null } as never }));
      toast.success("Renamed");
      setRenaming(false);
      onChanged();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not rename it");
    }
  }

  return (
    <section aria-label={`${store.name ?? store.id}: files and search`} className="grid gap-4">
      <div className="flex items-center justify-between gap-2">
        {renaming ? (
          <form
            className="flex gap-2"
            aria-label="Rename"
            onSubmit={(e) => {
              e.preventDefault();
              void rename();
            }}
          >
            <Input aria-label="Name" value={name} onChange={(e) => setName(e.target.value)} />
            <Button type="submit">Save</Button>
            <Button type="button" variant="ghost" onClick={() => setRenaming(false)}>
              Cancel
            </Button>
          </form>
        ) : (
          <h2 className="flex items-center gap-2 text-lg font-semibold">
            {store.name ?? store.id}
            {canWrite && (
              <Button variant="ghost" size="icon" aria-label="Rename" onClick={() => setRenaming(true)}>
                <PencilIcon />
              </Button>
            )}
          </h2>
        )}
        <Button variant="ghost" size="icon" aria-label="Close" onClick={onClose}>
          <XIcon />
        </Button>
      </div>
      <p className="text-sm text-muted-foreground">
        Embedded with <span className="font-mono">{store.embedding_model}</span>
        {store.dimensions ? ` (${store.dimensions} dimensions)` : ""}, in chunks of {store.chunk_size} tokens overlapping by {store.chunk_overlap}.
      </p>
      <Card>
        <CardHeader>
          <CardTitle>Files</CardTitle>
        </CardHeader>
        <CardContent>
          {files.error ? (
            <ErrorState error={files.error} retry={() => files.refetch()} />
          ) : files.isPending ? (
            <Skeleton className="h-16" />
          ) : files.data.data.length === 0 ? (
            <p className="text-sm text-muted-foreground">No files yet.</p>
          ) : (
            <Table aria-label="Files">
              <TableHeader>
                <TableRow>
                  <TableHead>File</TableHead>
                  <TableHead>Status</TableHead>
                  <TableHead>Chunks</TableHead>
                  <TableHead>Size</TableHead>
                  <TableHead>Added</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {files.data.data.map((f) => {
                  const error = (f.last_error as { message?: string } | null)?.message;
                  return (
                    <TableRow key={f.file_id} data-testid={`file-${f.filename}`}>
                      <TableCell>
                        <div>{f.filename}</div>
                        <div className="font-mono text-xs text-muted-foreground">{f.file_id}</div>
                      </TableCell>
                      <TableCell>
                        <Badge variant={f.status === "failed" ? "destructive" : f.status === "completed" ? "secondary" : "outline"}>{f.status.replace("_", " ")}</Badge>
                        {error && <div className="max-w-64 text-xs text-destructive">{error}</div>}
                      </TableCell>
                      <TableCell>{f.chunks}</TableCell>
                      <TableCell>{bytes(f.usage_bytes)}</TableCell>
                      <TableCell className="text-sm text-muted-foreground">{dateTime(f.created_at)}</TableCell>
                    </TableRow>
                  );
                })}
              </TableBody>
            </Table>
          )}
        </CardContent>
      </Card>
      {canWrite && <TrySearch store={store.id} />}
    </section>
  );
}

function TrySearch({ store }: { store: string }) {
  const [query, setQuery] = useState("");
  const [busy, setBusy] = useState(false);
  const [answer, setAnswer] = useState<{ data?: Hit[]; error?: string; ms: number } | null>(null);

  async function run() {
    if (!query.trim()) return;
    setBusy(true);
    try {
      setAnswer((await data(api.POST("/admin/v1/vector_stores/{id}/search", { params: { path: { id: store } }, body: { query: query.trim(), max_num_results: 5 } as never }))) as unknown as { data?: Hit[]; error?: string; ms: number });
    } catch (e) {
      setAnswer({ error: e instanceof Error ? e.message : "The search failed", ms: 0 });
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle>Try a search</CardTitle>
        <CardDescription>Embeds the query with the store&apos;s model and is recorded against you.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4">
        <form
          className="flex gap-2"
          aria-label="Search the store"
          onSubmit={(e) => {
            e.preventDefault();
            void run();
          }}
        >
          <Input aria-label="Query" placeholder="What to look for" value={query} onChange={(e) => setQuery(e.target.value)} />
          <Button type="submit" disabled={busy || !query.trim()}>
            {busy ? <LoaderCircleIcon className="animate-spin" /> : <SearchIcon />} Search
          </Button>
        </form>
        {answer && (
          <div role="status" aria-label="Search results" className="grid gap-2">
            <p className="text-xs text-muted-foreground">
              {answer.error ? "Failed" : `${answer.data?.length ?? 0} chunks`} in {answer.ms} ms
            </p>
            {answer.error ? (
              <p className="text-sm text-destructive">{answer.error}</p>
            ) : (
              <ol className="grid gap-2">
                {(answer.data ?? []).map((h, i) => (
                  <li key={i} className="rounded-md border p-3" data-testid="store-hit">
                    <div className="flex items-center justify-between text-xs text-muted-foreground">
                      <span>{h.filename}</span>
                      <span>score {h.score.toFixed(3)}</span>
                    </div>
                    <p className="whitespace-pre-wrap text-sm">{h.content.map((c) => c.text).join("\n")}</p>
                  </li>
                ))}
              </ol>
            )}
          </div>
        )}
      </CardContent>
    </Card>
  );
}
