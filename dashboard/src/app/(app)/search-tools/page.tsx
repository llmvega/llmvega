"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PencilIcon, PlusIcon, SearchIcon, Trash2Icon, XIcon } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { described, Field } from "@/components/forms/field";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Grants } from "@/components/tools/grants";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { money } from "@/lib/format";
import { useOrganizations } from "@/lib/organizations";
import { SEARCH_PROVIDER_LABEL, SEARCH_PROVIDERS, searchToolBody, searchToolProblems, SHARED, type SearchProvider, type SearchToolForm } from "@/lib/tools";

type Tool = Schemas["SearchToolView"];
interface Result {
  title?: string;
  url?: string;
  snippet?: string;
}

const label = (p: string) => SEARCH_PROVIDER_LABEL[p as SearchProvider] ?? p;

export default function SearchToolsPage() {
  const { can, canAt } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [editing, setEditing] = useState<Tool | "new" | null>(null);
  const [open, setOpen] = useState<string | null>(null);
  const orgs = useOrganizations(can("organizations:read"));
  const orgName = (id?: string | null) => orgs.data?.data.find((o) => o.id === id)?.name ?? "An organization";
  const tools = useQuery({ queryKey: ["search-tools"], queryFn: () => data(api.GET("/admin/v1/search_tools")) });
  const rows = tools.data?.data ?? [];
  const writable = (t: Tool) => canAt("search_tools:write", t.organization_id ? { type: "organization", id: t.organization_id } : { type: "instance" });
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["search-tools"] });
  const opened = rows.find((t) => t.name === open);

  return (
    <div className="space-y-6">
      <PageHeader
        title="Search tools"
        description="Web search services callers use at /v1/search/<name>, and models use as a tool. Their keys are sealed when stored and never shown."
        actions={
          can("search_tools:write") && (
            <Button onClick={() => setEditing("new")}>
              <PlusIcon /> Add a search tool
            </Button>
          )
        }
      />
      {tools.error ? (
        <ErrorState error={tools.error} retry={() => tools.refetch()} />
      ) : tools.isPending ? (
        <Skeleton className="h-48" />
      ) : rows.length === 0 ? (
        <EmptyState title="No search tools">Add one here, or name them under search_tools in the configuration file.</EmptyState>
      ) : (
        <div className="rounded-lg border">
          <Table aria-label="Search tools">
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>Service</TableHead>
                <TableHead>A search costs</TableHead>
                <TableHead>Belongs to</TableHead>
                <TableHead>Used by</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((t) => (
                <TableRow key={t.name} data-testid={`search-tool-${t.name}`}>
                  <TableCell>
                    <div className="flex items-center gap-2 font-medium">
                      {t.name}
                      {t.source === "file" && <Badge variant="outline">Configuration file</Badge>}
                      {!t.enabled && <Badge variant="secondary">Off</Badge>}
                      {!t.has_api_key && t.provider !== "searxng" && <Badge variant="destructive">No key</Badge>}
                    </div>
                    {t.description && <div className="max-w-64 truncate text-xs text-muted-foreground">{t.description}</div>}
                  </TableCell>
                  <TableCell>{label(t.provider)}</TableCell>
                  <TableCell>{t.cost_per_query ? money(t.cost_per_query) : <span className="text-muted-foreground">Nothing</span>}</TableCell>
                  <TableCell>{t.organization_id ? orgName(t.organization_id) : <Badge variant="outline">Shared</Badge>}</TableCell>
                  <TableCell>{t.available_to_all ? "Everyone" : "Those granted it"}</TableCell>
                  <TableCell className="text-right">
                    <div className="flex justify-end gap-1">
                      <Button variant="outline" size="sm" aria-label={`Open ${t.name}`} onClick={() => setOpen(open === t.name ? null : t.name)}>
                        {open === t.name ? "Close" : "Try and grant"}
                      </Button>
                      {t.source === "runtime" && writable(t) && (
                        <>
                          <Button variant="ghost" size="icon" aria-label={`Edit ${t.name}`} onClick={() => setEditing(t)}>
                            <PencilIcon />
                          </Button>
                          <Button
                            variant="ghost"
                            size="icon"
                            aria-label={`Delete ${t.name}`}
                            onClick={() =>
                              confirm({
                                title: `Delete ${t.name}?`,
                                body: "Every grant of it goes too, and callers can no longer search with it.",
                                confirm: "Delete",
                                destructive: true,
                                done: "Search tool deleted",
                                action: async () => {
                                  await data(api.DELETE("/admin/v1/search_tools/{id}", { params: { path: { id: t.id! } } }));
                                  if (open === t.name) setOpen(null);
                                  await refresh();
                                },
                              })
                            }
                          >
                            <Trash2Icon />
                          </Button>
                        </>
                      )}
                    </div>
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}

      {opened && (
        <section aria-label={`${opened.name}: try and grant`} className="grid gap-4">
          <div className="flex items-center justify-between">
            <h2 className="text-lg font-semibold">{opened.name}</h2>
            <Button variant="ghost" size="icon" aria-label="Close" onClick={() => setOpen(null)}>
              <XIcon />
            </Button>
          </div>
          {writable(opened) && <TrySearch key={opened.name} tool={opened.name} />}
          <Grants objectType="search_tool" objectId={opened.name} canGrant={canAt("search_tools:write", opened.organization_id ? { type: "organization", id: opened.organization_id } : { type: "instance" })} />
        </section>
      )}

      <Dialog open={editing !== null} onOpenChange={(v) => !v && setEditing(null)}>
        <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-xl">
          <DialogHeader>
            <DialogTitle>{editing === "new" ? "Add a search tool" : `Edit ${editing?.name ?? ""}`}</DialogTitle>
            <DialogDescription>Searches are recorded against the caller, at the cost set here.</DialogDescription>
          </DialogHeader>
          {editing !== null && (
            <ToolFormBody
              tool={editing === "new" ? undefined : editing}
              onSaved={() => {
                setEditing(null);
                void refresh();
              }}
            />
          )}
        </DialogContent>
      </Dialog>
      {dialog}
    </div>
  );
}

function TrySearch({ tool }: { tool: string }) {
  const [query, setQuery] = useState("");
  const [busy, setBusy] = useState(false);
  const [answer, setAnswer] = useState<{ results?: Result[]; error?: string; ms: number } | null>(null);

  async function run() {
    if (!query.trim()) return;
    setBusy(true);
    try {
      const v = (await data(api.POST("/admin/v1/search_tools/{id}/search", { params: { path: { id: tool } }, body: { query: query.trim(), max_results: 5 } as never }))) as unknown as {
        results?: Result[];
        error?: string;
        ms: number;
      };
      setAnswer(v);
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
        <CardDescription>Searches with the tool&apos;s key to see that it works. Not recorded or charged.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4">
        <form
          className="flex gap-2"
          aria-label="Try a search"
          onSubmit={(e) => {
            e.preventDefault();
            void run();
          }}
        >
          <Input aria-label="Query" placeholder="What to search for" value={query} onChange={(e) => setQuery(e.target.value)} />
          <Button type="submit" disabled={busy || !query.trim()}>
            {busy ? <LoaderCircleIcon className="animate-spin" /> : <SearchIcon />} Search
          </Button>
        </form>
        {answer && (
          <div role="status" aria-label="Search results" className="grid gap-2">
            <p className="text-xs text-muted-foreground">
              {answer.error ? "Failed" : `${answer.results?.length ?? 0} results`} in {answer.ms} ms
            </p>
            {answer.error ? (
              <p className="text-sm text-destructive">{answer.error}</p>
            ) : (
              <ol className="grid gap-2">
                {(answer.results ?? []).map((r, i) => (
                  <li key={i} className="rounded-md border p-3" data-testid="search-result">
                    <div className="font-medium">{r.title ?? r.url}</div>
                    {r.url && <div className="truncate font-mono text-xs text-muted-foreground">{r.url}</div>}
                    {r.snippet && <p className="text-sm">{r.snippet}</p>}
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

function ToolFormBody({ tool, onSaved }: { tool?: Tool; onSaved: () => void }) {
  const { can, canAt } = useSession();
  const shared = canAt("search_tools:write", { type: "instance" });
  const orgs = useOrganizations(can("organizations:read"));
  const [f, setF] = useState<SearchToolForm>({
    name: tool?.name ?? "",
    description: tool?.description ?? "",
    provider: (tool?.provider as SearchProvider) ?? "tavily",
    apiKey: "",
    hasKey: tool?.has_api_key ?? false,
    removeKey: false,
    apiBase: tool?.api_base ?? "",
    engineId: tool?.engine_id ?? "",
    costPerQuery: tool?.cost_per_query ?? "",
    owner: tool ? (tool.organization_id ?? SHARED) : shared ? SHARED : "",
    availableToAll: tool?.available_to_all ?? false,
    enabled: tool?.enabled ?? true,
    timeoutMs: String(tool?.timeout_ms ?? 30000),
  });
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const errors = tried ? searchToolProblems(f) : {};
  const set = <K extends keyof SearchToolForm>(k: K, v: SearchToolForm[K]) => setF((x) => ({ ...x, [k]: v }));

  async function save() {
    setTried(true);
    if (Object.keys(searchToolProblems(f)).length > 0) return;
    setBusy(true);
    try {
      const body = searchToolBody(f) as never;
      if (tool) await data(api.PUT("/admin/v1/search_tools/{id}", { params: { path: { id: tool.id! } }, body }));
      else await data(api.POST("/admin/v1/search_tools", { body }));
      toast.success(tool ? "Search tool saved" : "Search tool added");
      onSaved();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not save the search tool");
    } finally {
      setBusy(false);
    }
  }

  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={(e) => {
        e.preventDefault();
        void save();
      }}
    >
      <Field id="t-name" label="Name" hint="What callers name: /v1/search/<name>." error={errors.name}>
        <Input {...described("t-name", errors.name, true)} value={f.name} autoComplete="off" onChange={(e) => set("name", e.target.value)} />
      </Field>
      <Field id="t-provider" label="Service">
        <Select value={f.provider} onValueChange={(v) => set("provider", v as SearchProvider)}>
          <SelectTrigger id="t-provider">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {SEARCH_PROVIDERS.map((p) => (
              <SelectItem key={p} value={p}>
                {SEARCH_PROVIDER_LABEL[p]}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </Field>
      {f.provider !== "searxng" && (
        <Field id="t-key" label="Key" hint={f.hasKey ? "A key is stored. Type a new one to replace it." : "Sealed when stored, and never shown again."} error={errors.apiKey}>
          <Input {...described("t-key", errors.apiKey, true)} type="password" autoComplete="off" value={f.apiKey} onChange={(e) => set("apiKey", e.target.value)} />
        </Field>
      )}
      {f.hasKey && (
        <div className="flex items-center gap-2">
          <Checkbox id="t-remove-key" checked={f.removeKey} onCheckedChange={(v) => set("removeKey", v === true)} />
          <Label htmlFor="t-remove-key" className="font-normal">
            Remove the stored key
          </Label>
        </div>
      )}
      <Field id="t-base" label="Address" hint={f.provider === "searxng" ? "Your SearXNG instance." : "Optional: instead of the service's own."} error={errors.apiBase}>
        <Input {...described("t-base", errors.apiBase, true)} value={f.apiBase} autoComplete="off" onChange={(e) => set("apiBase", e.target.value)} />
      </Field>
      {f.provider === "google_pse" && (
        <Field id="t-engine" label="Search engine id (cx)" error={errors.engineId}>
          <Input {...described("t-engine", errors.engineId)} value={f.engineId} autoComplete="off" onChange={(e) => set("engineId", e.target.value)} />
        </Field>
      )}
      <Field id="t-cost" label="A search costs (dollars)" hint="Optional. Recorded against the caller and their budgets." error={errors.costPerQuery}>
        <Input {...described("t-cost", errors.costPerQuery, true)} inputMode="decimal" value={f.costPerQuery} onChange={(e) => set("costPerQuery", e.target.value)} />
      </Field>
      <Field id="t-description" label="Description" hint="Optional.">
        <Textarea {...described("t-description", undefined, true)} value={f.description} onChange={(e) => set("description", e.target.value)} />
      </Field>
      <Field id="t-timeout" label="Time limit (ms)" error={errors.timeoutMs}>
        <Input {...described("t-timeout", errors.timeoutMs)} inputMode="numeric" value={f.timeoutMs} onChange={(e) => set("timeoutMs", e.target.value)} />
      </Field>
      {!tool && (
        <Field id="t-owner" label="Belongs to" error={errors.owner}>
          <Select value={f.owner} onValueChange={(v) => set("owner", v)}>
            <SelectTrigger id="t-owner" aria-invalid={!!errors.owner}>
              <SelectValue placeholder="Choose an organization" />
            </SelectTrigger>
            <SelectContent>
              {shared && <SelectItem value={SHARED}>Shared by everyone</SelectItem>}
              {(orgs.data?.data ?? [])
                .filter((o) => canAt("search_tools:write", { type: "organization", id: o.id }))
                .map((o) => (
                  <SelectItem key={o.id} value={o.id}>
                    {o.name}
                  </SelectItem>
                ))}
            </SelectContent>
          </Select>
        </Field>
      )}
      <div className="flex items-center gap-2">
        <Checkbox id="t-all" checked={f.availableToAll} onCheckedChange={(v) => set("availableToAll", v === true)} />
        <Label htmlFor="t-all" className="font-normal">
          Open to every caller{f.owner !== SHARED && f.owner ? " in its organization" : ""}, without a grant
        </Label>
      </div>
      <div className="flex items-center gap-2">
        <Checkbox id="t-enabled" checked={f.enabled} onCheckedChange={(v) => set("enabled", v === true)} />
        <Label htmlFor="t-enabled" className="font-normal">
          On
        </Label>
      </div>
      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />}
          {tool ? "Save" : "Add search tool"}
        </Button>
      </div>
    </form>
  );
}
