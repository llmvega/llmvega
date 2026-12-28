"use client";

import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { PlusIcon, SearchIcon, XIcon } from "lucide-react";
import { useRouter, useSearchParams } from "next/navigation";
import { Suspense, useState } from "react";
import { ExportButton } from "@/components/export-button";
import { RequestTable } from "@/components/requests/request-table";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { api, data } from "@/lib/api/client";
import { ScopeNote } from "@/components/shell/scope-note";
import { useSession } from "@/lib/api/session";
import { useNames } from "@/lib/entities";
import { isWindow, LOG_FILTERS, logFilters, OUTCOMES, windowStart, WINDOWS, type LogFilterName, type LogWindow } from "@/lib/requests";

const LISTED = ["team_id", "organization_id", "project_id"] as const;
type Listed = (typeof LISTED)[number];
const isListed = (n: LogFilterName): n is Listed => (LISTED as readonly string[]).includes(n);

function useListed(name: LogFilterName) {
  const { can } = useSession();
  return useQuery({
    queryKey: [name === "team_id" ? "teams" : name === "organization_id" ? "organizations" : "projects", "all"],
    queryFn: () =>
      name === "team_id"
        ? data(api.GET("/admin/v1/teams", { params: { query: { limit: "200" } } }))
        : name === "organization_id"
          ? data(api.GET("/admin/v1/organizations", { params: { query: { limit: "200" } } }))
          : data(api.GET("/admin/v1/projects", { params: { query: { limit: "200" } } })),
    enabled: isListed(name) && can(name === "team_id" ? "teams:read" : name === "organization_id" ? "organizations:read" : "projects:read"),
  });
}

function FilterPicker({ taken, onAdd }: { taken: Partial<Record<LogFilterName, string>>; onAdd: (name: LogFilterName, value: string) => void }) {
  const free = LOG_FILTERS.filter((f) => !taken[f.name]);
  const [name, setName] = useState<LogFilterName>(free[0]?.name ?? "model");
  const [value, setValue] = useState("");
  const lists = useListed(name);
  if (free.length === 0) return null;
  const chosen = free.some((f) => f.name === name) ? name : free[0]!.name;
  return (
    <form
      className="flex flex-wrap items-end gap-2"
      onSubmit={(e) => {
        e.preventDefault();
        if (value.trim()) onAdd(chosen, value.trim());
        setValue("");
      }}
    >
      <div className="grid gap-1.5">
        <Label htmlFor="lf-name">Only where</Label>
        <Select
          value={chosen}
          onValueChange={(v) => {
            setName(v as LogFilterName);
            setValue("");
          }}
        >
          <SelectTrigger id="lf-name" className="w-44">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {free.map((f) => (
              <SelectItem key={f.name} value={f.name}>
                {f.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>
      <div className="grid gap-1.5">
        <Label htmlFor="lf-value">is</Label>
        {chosen === "status" ? (
          <Select value={value} onValueChange={setValue}>
            <SelectTrigger id="lf-value" className="w-56">
              <SelectValue placeholder="Choose" />
            </SelectTrigger>
            <SelectContent>
              {Object.entries(OUTCOMES).map(([v, label]) => (
                <SelectItem key={v} value={v}>
                  {label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        ) : isListed(chosen) ? (
          <Select value={value} onValueChange={setValue}>
            <SelectTrigger id="lf-value" className="w-56">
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
          <Input
            id="lf-value"
            className="w-56"
            placeholder={chosen === "key_id" || chosen === "user_id" ? "Its id" : chosen === "error_code" ? "Such as rate_limit_exceeded" : "Exactly"}
            value={value}
            onChange={(e) => setValue(e.target.value)}
          />
        )}
      </div>
      <Button type="submit" variant="outline" disabled={!value.trim()}>
        <PlusIcon /> Add the filter
      </Button>
    </form>
  );
}

function FilterChip({ name, value, onRemove }: { name: LogFilterName; value: string; onRemove: () => void }) {
  const filter = LOG_FILTERS.find((f) => f.name === name)!;
  const named = useNames(filter.kind, [value])(value);
  const label = name === "status" ? (OUTCOMES[value] ?? value) : named;
  return (
    <Badge variant="secondary" className="gap-1">
      {filter.label}: {label}
      <button type="button" aria-label={`Remove the filter ${filter.label} ${label}`} onClick={onRemove} className="rounded-sm hover:text-destructive">
        <XIcon />
      </button>
    </Badge>
  );
}

/** Searches what was said in the stored bodies, which the API does over 30 days at most. */
function BodySearch({ value, allowed, onSearch }: { value: string; allowed: boolean; onSearch: (text: string) => void }) {
  const [text, setText] = useState(value);
  const short = text.trim().length > 0 && text.trim().length < 3;
  return (
    <form
      className="grid gap-1.5"
      onSubmit={(e) => {
        e.preventDefault();
        if (!short) onSearch(text.trim());
      }}
    >
      <Label htmlFor="l-said">Search what was said</Label>
      <div className="flex gap-2">
        <Input
          id="l-said"
          className="w-64"
          value={text}
          disabled={!allowed}
          placeholder={allowed ? "Text in the request or answer" : "Choose 30 days or less"}
          aria-describedby="l-said-note"
          onChange={(e) => setText(e.target.value)}
        />
        <Button type="submit" variant="outline" size="icon" aria-label="Search" disabled={!allowed || short}>
          <SearchIcon />
        </Button>
      </div>
      <p id="l-said-note" className="text-xs text-muted-foreground">
        {short ? "At least 3 characters." : "Only requests whose bodies were kept, and that you may read."}
      </p>
    </form>
  );
}

function Logs() {
  const router = useRouter();
  const params = useSearchParams();
  const { can } = useSession();
  const said = params.get("said")?.trim() ?? "";
  const requested = params.get("window");
  const window: LogWindow = isWindow(requested) ? requested : "24h";
  const filters = logFilters(params);
  const [follow, setFollow] = useState(false);
  // Pages are per view: changing what is shown starts again from the newest.
  const view = params.toString();
  const [paging, setPaging] = useState<{ view: string; cursors: (string | undefined)[] }>({ view, cursors: [undefined] });
  const cursors = paging.view === view ? paging.cursors : [undefined];
  const cursor = cursors[cursors.length - 1];
  const from = windowStart(window);
  // The window's start moves with the clock; it is fixed per page so a page stays put while read.
  const [startedAt] = useState(() => Date.now());
  const query = { ...filters, ...(from ? { from } : {}) };
  // Bodies are never exported, so the search goes to the list alone, and only over a bounded window.
  const searchable = window !== "all";
  const listQuery = { ...query, ...(said && searchable ? { body_contains: said } : {}) };

  const requests = useQuery({
    queryKey: ["requests", view, cursor ?? null, follow ? "follow" : startedAt],
    queryFn: () => data(api.GET("/admin/v1/requests", { params: { query: { ...listQuery, limit: "50", ...(cursor ? { cursor } : {}) } } })),
    placeholderData: keepPreviousData,
    refetchInterval: follow && !cursor ? 5000 : false,
  });

  const setView = (next: { window?: LogWindow; filters?: Partial<Record<LogFilterName, string>>; said?: string }) => {
    const q = new URLSearchParams();
    const w = next.window ?? window;
    if (w !== "24h") q.set("window", w);
    for (const [k, v] of Object.entries(next.filters ?? filters)) if (v) q.set(k, v);
    const text = next.said ?? said;
    if (text) q.set("said", text);
    const s = q.toString();
    router.replace(s ? `/logs?${s}` : "/logs");
  };

  const rows = requests.data?.data ?? [];
  return (
    <>
      <PageHeader
        title="Request log"
        description="Every request, newest first, with who sent it, what answered, what it cost and how long it took."
        actions={<ExportButton kind="requests" query={query} />}
      />
      <ScopeNote permission="requests:read" what="requests" />
      <div className="flex flex-wrap items-end gap-4" aria-label="Filters" role="group">
        <div className="grid gap-1.5">
          <Label htmlFor="l-window">When</Label>
          <Select value={window} onValueChange={(v) => setView({ window: v as LogWindow })}>
            <SelectTrigger id="l-window" className="w-44">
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
        <FilterPicker key={view} taken={filters} onAdd={(name, value) => setView({ filters: { ...filters, [name]: value } })} />
        {can("requests.bodies:read") && <BodySearch key={said} value={said} allowed={searchable} onSearch={(text) => setView({ said: text })} />}
        <div className="flex items-center gap-2 pb-2">
          <Checkbox id="l-follow" checked={follow} onCheckedChange={(v) => setFollow(v === true)} disabled={!!cursor} />
          <Label htmlFor="l-follow">Show new requests as they come</Label>
        </div>
      </div>
      {(Object.keys(filters).length > 0 || (said && searchable)) && (
        <div className="flex flex-wrap gap-2" aria-label="Filters in use">
          {said && searchable && (
            <Badge variant="secondary" className="gap-1">
              Said: “{said}”
              <button type="button" aria-label="Stop searching what was said" onClick={() => setView({ said: "" })} className="rounded-sm hover:text-destructive">
                <XIcon />
              </button>
            </Badge>
          )}
          {Object.entries(filters).map(([name, value]) => (
            <FilterChip
              key={name}
              name={name as LogFilterName}
              value={value!}
              onRemove={() => {
                const next = { ...filters };
                delete next[name as LogFilterName];
                setView({ filters: next });
              }}
            />
          ))}
        </div>
      )}
      {requests.error ? (
        <ErrorState error={requests.error} retry={() => requests.refetch()} />
      ) : requests.isPending ? (
        <Skeleton className="h-80" />
      ) : rows.length === 0 ? (
        <EmptyState title={cursor ? "No more requests" : "No requests here"}>
          {Object.keys(filters).length || said || window !== "all" ? "None match: widen the time or take off a filter." : "Requests appear here a moment after they are made."}
        </EmptyState>
      ) : (
        <RequestTable rows={rows} />
      )}
      {requests.data && (cursors.length > 1 || requests.data.has_more) && (
        <div className="flex justify-end gap-2">
          <Button variant="outline" size="sm" disabled={cursors.length === 1} onClick={() => setPaging({ view, cursors: cursors.slice(0, -1) })}>
            Newer
          </Button>
          <Button
            variant="outline"
            size="sm"
            disabled={!requests.data.has_more}
            onClick={() => {
              setFollow(false);
              setPaging({ view, cursors: [...cursors, requests.data.next_cursor ?? undefined] });
            }}
          >
            Older
          </Button>
        </div>
      )}
    </>
  );
}

export default function LogsPage() {
  return (
    <Suspense fallback={<Skeleton className="h-80" />}>
      <Logs />
    </Suspense>
  );
}
