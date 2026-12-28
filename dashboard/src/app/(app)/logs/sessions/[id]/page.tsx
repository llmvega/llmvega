"use client";

import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { ArrowLeftIcon } from "lucide-react";
import Link from "next/link";
import { useParams } from "next/navigation";
import { useState } from "react";
import { Stat } from "@/components/overview/stat";
import { RequestTable } from "@/components/requests/request-table";
import { ErrorState } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Skeleton } from "@/components/ui/skeleton";
import { api, data } from "@/lib/api/client";
import { count, dateTime, money } from "@/lib/format";
import { millis } from "@/lib/requests";

/** One session's requests: an agent's run, or a conversation, as its caller named it. */
export default function SessionPage() {
  const { id: raw } = useParams<{ id: string }>();
  const id = decodeURIComponent(raw);
  const [cursors, setCursors] = useState<(string | undefined)[]>([undefined]);
  const cursor = cursors[cursors.length - 1];
  const summary = useQuery({
    queryKey: ["session", id],
    queryFn: () => data(api.GET("/admin/v1/sessions/{id}", { params: { path: { id } } })),
  });
  const requests = useQuery({
    queryKey: ["requests", "session", id, cursor ?? null],
    queryFn: () => data(api.GET("/admin/v1/requests", { params: { query: { session_id: id, limit: "50", ...(cursor ? { cursor } : {}) } } })),
    placeholderData: keepPreviousData,
  });

  const s = summary.data;
  const span = s ? new Date(s.last_request_at).getTime() - new Date(s.first_request_at).getTime() : null;
  return (
    <>
      <Link href="/logs" className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
        <ArrowLeftIcon className="size-4" /> Request log
      </Link>
      <div className="space-y-1">
        <h1 className="text-2xl font-semibold tracking-tight">
          Session <span className="font-mono text-xl">{id}</span>
        </h1>
        <p className="text-sm text-muted-foreground">Every request its caller sent with this session, together.</p>
      </div>
      {summary.error ? (
        <ErrorState error={summary.error} retry={() => summary.refetch()} />
      ) : (
        <>
          <div className="grid gap-4 sm:grid-cols-2 lg:grid-cols-4">
            <Stat label="Requests" value={count(s?.requests)} detail={s ? `${count(s.failures)} failed` : undefined} loading={!s} />
            <Stat label="Spend" value={money(s?.spend)} detail="of requests with a known price" loading={!s} />
            <Stat label="Tokens in · out" value={s ? `${count(s.prompt_tokens, { compact: true })} · ${count(s.completion_tokens, { compact: true })}` : ""} loading={!s} />
            <Stat label="Ran for" value={millis(span)} detail={s ? `from ${dateTime(s.first_request_at)}` : undefined} loading={!s} />
          </div>
          {s && s.models.length > 0 && (
            <div className="flex flex-wrap items-center gap-2 text-sm">
              <span className="text-muted-foreground">Models used:</span>
              {s.models.map((m) => (
                <Badge key={m} variant="outline">
                  {m}
                </Badge>
              ))}
            </div>
          )}
        </>
      )}
      {requests.error ? (
        <ErrorState error={requests.error} retry={() => requests.refetch()} />
      ) : requests.isPending ? (
        <Skeleton className="h-60" />
      ) : (
        <RequestTable rows={requests.data.data} />
      )}
      {requests.data && (cursors.length > 1 || requests.data.has_more) && (
        <div className="flex justify-end gap-2">
          <Button variant="outline" size="sm" disabled={cursors.length === 1} onClick={() => setCursors((c) => c.slice(0, -1))}>
            Newer
          </Button>
          <Button variant="outline" size="sm" disabled={!requests.data.has_more} onClick={() => setCursors((c) => [...c, requests.data.next_cursor ?? undefined])}>
            Older
          </Button>
        </div>
      )}
    </>
  );
}
