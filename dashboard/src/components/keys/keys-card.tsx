"use client";

import { useQuery } from "@tanstack/react-query";
import Link from "next/link";
import { displayName, masked, STATUS_BADGE, statusOf } from "@/components/keys/status";
import { EmptyState, ErrorState } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { relative } from "@/lib/format";

/** Whose keys: one team's, one project's, or one person's. */
export type KeyOwner = { team_id: string } | { project_id: string } | { user_id: string };

/** The newest hundred keys of a team, a project or a person, linking to each key's page. */
export function KeysCard({ owner, description, empty }: { owner: KeyOwner; description: string; empty: string }) {
  const keys = useQuery({
    queryKey: ["keys", owner],
    queryFn: () => data(api.GET("/admin/v1/keys", { params: { query: { ...owner, limit: "100", sort: "created_at", order: "desc" } } })),
  });
  return (
    <Card>
      <CardHeader>
        <CardTitle>Keys</CardTitle>
        <CardDescription>{description}</CardDescription>
      </CardHeader>
      <CardContent>
        {keys.error ? (
          <ErrorState error={keys.error} retry={() => keys.refetch()} />
        ) : keys.isPending ? (
          <Skeleton className="h-16" />
        ) : keys.data.data.length === 0 ? (
          <EmptyState title="No keys yet">{empty}</EmptyState>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>Key</TableHead>
                <TableHead>Status</TableHead>
                <TableHead>Last used</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {keys.data.data.map((k) => {
                const status = statusOf(k);
                return (
                  <TableRow key={k.id}>
                    <TableCell className="font-medium">
                      <Link href={`/keys/${k.id}`} className="underline-offset-4 hover:underline">
                        {displayName(k)}
                      </Link>
                    </TableCell>
                    <TableCell className="font-mono text-xs text-muted-foreground">{masked(k)}</TableCell>
                    <TableCell>
                      <Badge variant={STATUS_BADGE[status].variant}>{STATUS_BADGE[status].label}</Badge>
                    </TableCell>
                    <TableCell className="text-muted-foreground">{relative(k.last_used_at)}</TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        )}
      </CardContent>
    </Card>
  );
}
