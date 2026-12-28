"use client";

import { useQuery } from "@tanstack/react-query";
import { useId, useState } from "react";
import { Meter } from "@/components/meter";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { api, data, type Schemas } from "@/lib/api/client";
import { count } from "@/lib/format";

type RateLimit = Schemas["RateLimit"];

const PARTS = [
  ["rpm", "requests a minute"],
  ["tpm", "tokens a minute"],
  ["tpd", "tokens a day"],
  ["max_parallel", "at once"],
] as const;

/** How many of a limit's requests a session asked about has made: sessions are counted one by one. */
function SessionUse({ limit, label }: { limit: RateLimit; label: string }) {
  const id = useId();
  const [typed, setTyped] = useState("");
  const [session, setSession] = useState("");
  const use = useQuery({
    queryKey: ["rate-limit", limit.id, "usage", session],
    queryFn: () => data(api.GET("/admin/v1/rate_limits/{id}/usage", { params: { path: { id: limit.id }, query: { session_id: session } } })),
    enabled: session !== "",
    refetchInterval: 5_000,
    retry: false,
  });
  const most = limit.max_session_requests ?? 0;
  const m = use.data?.session;
  return (
    <div className="grid gap-1">
      <span className="text-xs text-muted-foreground">{count(most)} requests a session (counted per session)</span>
      <form
        className="flex gap-1"
        onSubmit={(e) => {
          e.preventDefault();
          setSession(typed.trim());
        }}
      >
        <label htmlFor={id} className="sr-only">
          Session ID for {label}
        </label>
        <Input id={id} className="h-7 w-40 text-xs" placeholder="Session ID" maxLength={512} value={typed} onChange={(e) => setTyped(e.target.value)} />
        <Button type="submit" variant="outline" size="sm" className="h-7" disabled={typed.trim() === ""}>
          Look up
        </Button>
      </form>
      {session && use.isPending && <Skeleton className="h-6 w-40" />}
      {session && use.error && <span className="text-xs text-muted-foreground">Not readable now</span>}
      {session && m && <Meter label={`${label}: requests in session ${session}`} used={m.used} limit={m.limit} text={`${count(m.used)} of ${count(m.limit)} requests in this session`} />}
    </div>
  );
}

/** What a limit is using now, read from the gateway's counters every few seconds. */
export function LimitUse({ limit, label }: { limit: RateLimit; label: string }) {
  const use = useQuery({
    queryKey: ["rate-limit", limit.id, "usage"],
    queryFn: () => data(api.GET("/admin/v1/rate_limits/{id}/usage", { params: { path: { id: limit.id } } })),
    refetchInterval: 5_000,
    retry: false,
  });
  if (use.isPending) return <Skeleton className="h-8 w-40" />;
  if (use.error) return <span className="text-xs text-muted-foreground">Not readable now</span>;
  const shown = PARTS.filter(([part]) => use.data[part]);
  return (
    <div className="grid gap-2">
      {shown.map(([part, unit]) => {
        const m = use.data[part]!;
        return <Meter key={part} label={`${label}: ${unit} in use`} used={m.used} limit={m.limit} text={`${count(m.used)} of ${count(m.limit)} ${unit}`} />;
      })}
      {limit.max_session_requests != null && <SessionUse limit={limit} label={label} />}
      {use.data.counted === "this_instance" && <span className="text-xs text-muted-foreground">Counted on this instance only</span>}
    </div>
  );
}
