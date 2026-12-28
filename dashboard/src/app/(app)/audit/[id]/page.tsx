"use client";

import { useQuery } from "@tanstack/react-query";
import { ArrowLeftIcon } from "lucide-react";
import Link from "next/link";
import { useParams } from "next/navigation";
import { useAuditNames } from "@/components/audit/audit-names";
import { ErrorState } from "@/components/states";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { actorOf, changes, objectHref, shown } from "@/lib/audit";
import { dateTime } from "@/lib/format";

export default function AuditEntryPage() {
  const { id } = useParams<{ id: string }>();
  const entry = useQuery({
    queryKey: ["audit-entry", id],
    queryFn: () => data(api.GET("/admin/v1/audit/{id}", { params: { path: { id } } })),
  });
  const names = useAuditNames(entry.data ? [entry.data] : []);

  const back = (
    <Link href="/audit" className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
      <ArrowLeftIcon className="size-4" /> Audit log
    </Link>
  );
  if (entry.error)
    return (
      <>
        {back}
        <ErrorState error={entry.error} retry={() => entry.refetch()} />
      </>
    );
  if (entry.isPending)
    return (
      <>
        {back}
        <Skeleton className="h-80" />
      </>
    );

  const e = entry.data;
  const actor = actorOf(e);
  const href = objectHref(e.object_type, e.object_id);
  const list = changes(e.before, e.after);
  const made = e.before == null && e.after != null;
  const removed = e.after == null && e.before != null;

  return (
    <>
      {back}
      <div className="space-y-1">
        <h1 className="font-mono text-2xl font-semibold tracking-tight">{e.action}</h1>
        <p className="text-sm text-muted-foreground">
          {dateTime(e.at)} · by{" "}
          {actor.kind === "user" ? (
            <Link href={`/users/${actor.id}`} className="underline underline-offset-4">
              {names.actor(e)}
            </Link>
          ) : actor.kind === "key" ? (
            <Link href={`/keys/${actor.id}`} className="underline underline-offset-4">
              {names.actor(e)}
            </Link>
          ) : (
            names.actor(e)
          )}
        </p>
      </div>

      <Card>
        <CardHeader>
          <CardTitle>
            {href ? (
              <Link href={href} className="underline-offset-4 hover:underline">
                {names.object(e)}
              </Link>
            ) : (
              names.object(e)
            )}
          </CardTitle>
          <CardDescription>
            {made ? "Made with these values." : removed ? "Removed. These are the values it had." : `${list.length} ${list.length === 1 ? "field" : "fields"} changed.`}{" "}
            Fields named as secrets are blanked before they are recorded.
          </CardDescription>
        </CardHeader>
        <CardContent>
          {list.length === 0 ? (
            <p className="text-sm text-muted-foreground">Nothing recorded as changed.</p>
          ) : (
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Field</TableHead>
                  {!made && <TableHead>Before</TableHead>}
                  {!removed && <TableHead>After</TableHead>}
                </TableRow>
              </TableHeader>
              <TableBody>
                {list.map((c) => (
                  <TableRow key={c.field || "value"}>
                    <TableCell className="font-mono text-xs">{c.field || "value"}</TableCell>
                    {!made && <TableCell className="max-w-md break-all font-mono text-xs whitespace-pre-wrap">{shown(c.before)}</TableCell>}
                    {!removed && <TableCell className="max-w-md break-all font-mono text-xs whitespace-pre-wrap">{shown(c.after)}</TableCell>}
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          )}
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Where it came from</CardTitle>
        </CardHeader>
        <CardContent>
          <dl className="grid grid-cols-[minmax(8rem,auto)_1fr] gap-x-6 gap-y-2 text-sm">
            <dt className="text-muted-foreground">Entry</dt>
            <dd>{e.id}</dd>
            <dt className="text-muted-foreground">Request ID</dt>
            <dd className="font-mono text-xs">{e.request_id ?? "—"}</dd>
            <dt className="text-muted-foreground">History of this</dt>
            <dd>
              <Link href={`/audit?object_type=${encodeURIComponent(e.object_type)}&object_id=${encodeURIComponent(e.object_id)}`} className="underline underline-offset-4">
                Every change to it
              </Link>
            </dd>
          </dl>
        </CardContent>
      </Card>
    </>
  );
}
