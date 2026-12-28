"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PlusIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { ErrorState } from "@/components/states";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { relative } from "@/lib/format";
import { describeGuardrail, PHASE_LABEL, type Guardrail, type GuardrailAttachment } from "@/lib/guardrails";

export type GuardedType = "key" | "team" | "project" | "organization";

/**
 * The guardrails attached to one key, team, project or organization, on its own page, with those
 * that check every request noted beside them. Its administrators attach and detach them here.
 */
export function EntityGuardrails({ type, id, what }: { type: GuardedType; id: string; what: string }) {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [choice, setChoice] = useState("");
  const [busy, setBusy] = useState(false);
  const readable = can("guardrails:read");
  const guardrails = useQuery({
    queryKey: ["guardrails"],
    queryFn: async () => (await data(api.GET("/admin/v1/guardrails"))) as unknown as { data: Guardrail[] },
    enabled: readable,
  });
  const attachments = useQuery({
    queryKey: ["guardrail-attachments"],
    queryFn: async () => (await data(api.GET("/admin/v1/guardrail_attachments"))) as unknown as { data: GuardrailAttachment[] },
    enabled: readable,
  });
  if (!readable) return null;

  const all = guardrails.data?.data ?? [];
  const byName = new Map(all.map((g) => [g.name, g]));
  const here = (attachments.data?.data ?? []).filter((a) => a.target_type === type && a.target_id === id);
  const attached = new Set(here.map((a) => a.guardrail));
  const everywhere = all.filter((g) => g.default_on && g.enabled !== false);
  const offered = all.filter((g) => !attached.has(g.name) && !g.default_on).sort((a, b) => a.name.localeCompare(b.name));
  const write = can("guardrails:write");
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["guardrail-attachments"] });

  async function attach() {
    if (!choice) return;
    setBusy(true);
    try {
      await data(api.POST("/admin/v1/guardrail_attachments", { body: { guardrail: choice, target_type: type, target_id: id } }));
      await refresh();
      toast.success("Attached");
      setChoice("");
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not attach it.");
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle>Guardrails</CardTitle>
        <CardDescription>Those attached to {what}. Those on what it belongs to, and on the models it uses, check its requests as well.</CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {guardrails.error || attachments.error ? (
          <ErrorState error={guardrails.error ?? attachments.error} retry={() => (guardrails.refetch(), attachments.refetch())} />
        ) : guardrails.isPending || attachments.isPending ? (
          <Skeleton className="h-20" />
        ) : here.length === 0 ? (
          <p className="text-sm text-muted-foreground">None attached to {what}.</p>
        ) : (
          <div className="rounded-lg border">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Guardrail</TableHead>
                  <TableHead>What it checks</TableHead>
                  <TableHead>When</TableHead>
                  <TableHead>Attached</TableHead>
                  <TableHead>
                    <span className="sr-only">Actions</span>
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {here.map((a) => {
                  const g = byName.get(a.guardrail);
                  return (
                    <TableRow key={a.id} data-testid={`guardrail-here-${a.guardrail}`}>
                      <TableCell className="font-medium">
                        {g ? (
                          <Link href={`/guardrails/${g.id}`} className="underline-offset-4 hover:underline">
                            {a.guardrail}
                          </Link>
                        ) : (
                          a.guardrail
                        )}
                        {g?.enabled === false && <span className="ml-2 text-xs text-muted-foreground">off</span>}
                      </TableCell>
                      <TableCell className="text-muted-foreground">{g ? describeGuardrail(g) : "—"}</TableCell>
                      <TableCell className="text-muted-foreground">{g?.phases?.map((p) => PHASE_LABEL[p]).join(", ") || "—"}</TableCell>
                      <TableCell className="text-muted-foreground">{relative(a.created_at)}</TableCell>
                      <TableCell className="text-right">
                        {write && (
                          <Button
                            variant="ghost"
                            size="icon"
                            aria-label={`Detach ${a.guardrail}`}
                            onClick={() =>
                              confirm({
                                title: `Detach ${a.guardrail}?`,
                                body: `It stops checking requests from ${what} from the next one.`,
                                confirm: "Detach",
                                destructive: true,
                                done: "Detached",
                                action: async () => {
                                  await data(api.DELETE("/admin/v1/guardrail_attachments/{id}", { params: { path: { id: a.id } } }));
                                  await refresh();
                                },
                              })
                            }
                          >
                            <Trash2Icon />
                          </Button>
                        )}
                      </TableCell>
                    </TableRow>
                  );
                })}
              </TableBody>
            </Table>
          </div>
        )}
        {everywhere.length > 0 && (
          <p className="text-sm text-muted-foreground" data-testid="guardrails-everywhere">
            Also checking every request: {everywhere.map((g) => g.name).join(", ")}.
          </p>
        )}
        {write && offered.length > 0 && (
          <div className="flex flex-wrap items-end gap-2">
            <div className="grid gap-1.5">
              <Label htmlFor={`eg-${type}`}>Attach a guardrail</Label>
              <Select value={choice} onValueChange={setChoice}>
                <SelectTrigger id={`eg-${type}`} className="w-64">
                  <SelectValue placeholder="Choose one" />
                </SelectTrigger>
                <SelectContent>
                  {offered.map((g) => (
                    <SelectItem key={g.name} value={g.name}>
                      {g.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
            <Button variant="outline" onClick={attach} disabled={!choice || busy}>
              {busy ? <LoaderCircleIcon className="animate-spin" /> : <PlusIcon />} Attach
            </Button>
          </div>
        )}
      </CardContent>
      {dialog}
    </Card>
  );
}
