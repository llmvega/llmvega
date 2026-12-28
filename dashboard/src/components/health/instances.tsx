"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useConfirm } from "@/components/confirm";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { ErrorState } from "@/components/states";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { dateTime, relative } from "@/lib/format";

const STATE: Record<string, { label: string; variant: "success" | "warning" | "secondary" }> = {
  up: { label: "Up", variant: "success" },
  draining: { label: "Shutting down", variant: "warning" },
  drained: { label: "Drained", variant: "warning" },
  silent: { label: "Not heard from", variant: "secondary" },
};

/** Every instance of the gateway heard from in the last day, as each last said it was doing. */
export function Instances() {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const list = useQuery({ queryKey: ["instances"], queryFn: () => data(api.GET("/admin/v1/instances")), refetchInterval: 15_000 });
  const mayDrain = can("deployments:write");
  async function act(id: string, action: "drain" | "resume") {
    const path = { params: { path: { id } } };
    await data(
      action === "drain"
        ? api.POST("/admin/v1/instances/{id}:drain", path)
        : api.POST("/admin/v1/instances/{id}:resume", path),
    );
    await queryClient.invalidateQueries({ queryKey: ["instances"] });
  }
  return (
    <Card>
      <CardHeader>
        <CardTitle>Instances</CardTitle>
        <CardDescription>
          Every instance heard from in the last day. Each says it is alive every {list.data?.heartbeat_secs ?? 15} seconds.
        </CardDescription>
      </CardHeader>
      <CardContent>
        {list.error ? (
          <ErrorState error={list.error} retry={() => list.refetch()} />
        ) : list.isPending ? (
          <Skeleton className="h-24" />
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Instance</TableHead>
                <TableHead>State</TableHead>
                <TableHead>Version</TableHead>
                <TableHead>Running since</TableHead>
                <TableHead>Last heard from</TableHead>
                {mayDrain && <TableHead className="w-0" />}
              </TableRow>
            </TableHeader>
            <TableBody>
              {list.data.data.map((i) => {
                const key = i.state === "draining" && i.drain_requested ? "drained" : i.state;
                const state = STATE[key] ?? { label: i.state, variant: "secondary" as const };
                return (
                  <TableRow key={i.id} data-testid={`instance-${i.id}`}>
                    <TableCell>
                      <div className="font-medium">
                        {i.name}
                        {i.this && <span className="ml-2 text-xs font-normal text-muted-foreground">(this one)</span>}
                      </div>
                      <div className="font-mono text-xs text-muted-foreground">{i.id}</div>
                    </TableCell>
                    <TableCell>
                      <Badge variant={state.variant}>{state.label}</Badge>
                    </TableCell>
                    <TableCell className="tabular-nums">{i.version}</TableCell>
                    <TableCell className="text-sm">{dateTime(i.started_at)}</TableCell>
                    <TableCell className="text-sm text-muted-foreground">{relative(i.last_seen_at)}</TableCell>
                    {mayDrain && (
                      <TableCell>
                        {i.drain_requested ? (
                          <Button
                            size="sm"
                            variant="outline"
                            onClick={() =>
                              confirm({
                                title: `Let ${i.name} take requests again?`,
                                body: "It says it is ready again, so the load balancer sends it requests.",
                                confirm: "Resume",
                                action: () => act(i.id, "resume"),
                                done: `${i.name} takes requests again`,
                              })
                            }
                          >
                            Resume
                          </Button>
                        ) : (
                          i.state === "up" && (
                            <Button
                              size="sm"
                              variant="outline"
                              onClick={() =>
                                confirm({
                                  title: `Drain ${i.name}?`,
                                  body: "It stops saying it is ready, so the load balancer sends it nothing new. It still answers what reaches it, and stays drained until resumed.",
                                  confirm: "Drain",
                                  action: () => act(i.id, "drain"),
                                  done: `${i.name} is draining`,
                                })
                              }
                            >
                              Drain
                            </Button>
                          )
                        )}
                      </TableCell>
                    )}
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        )}
      </CardContent>
      {dialog}
    </Card>
  );
}
