"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon } from "lucide-react";
import Link from "next/link";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { Field } from "@/components/forms/field";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { useNames } from "@/lib/entities";
import { relative } from "@/lib/format";
import { describeGuardrail, type Guardrail } from "@/lib/guardrails";

type Submission = Schemas["GuardrailSubmission"];

const STATUS: Record<string, { label: string; variant: "secondary" | "outline" | "destructive" }> = {
  pending: { label: "Waiting", variant: "outline" },
  approved: { label: "Approved", variant: "secondary" },
  declined: { label: "Declined", variant: "destructive" },
  withdrawn: { label: "Withdrawn", variant: "outline" },
};

/** Guardrails teams have asked for: waiting ones to approve or decline, and what became of others. */
export function Submissions() {
  const { canAt } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [declining, setDeclining] = useState<Submission | null>(null);
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState(false);
  const submissions = useQuery({ queryKey: ["guardrail-submissions"], queryFn: () => data(api.GET("/admin/v1/guardrail_submissions")) });
  const rows = submissions.data?.data ?? [];
  const teamName = useNames("team", rows.map((r) => r.team_id));
  const admin = canAt("guardrails:write", { type: "instance" });
  const refresh = () => Promise.all([queryClient.invalidateQueries({ queryKey: ["guardrail-submissions"] }), queryClient.invalidateQueries({ queryKey: ["guardrails"] }), queryClient.invalidateQueries({ queryKey: ["guardrail-attachments"] })]);
  if (rows.length === 0) return null;

  return (
    <Card>
      <CardHeader>
        <CardTitle>Asked for by teams</CardTitle>
        <CardDescription>{admin ? "Each applies only to its team once approved. Credentials are hidden here as everywhere." : "What your teams have asked for, and what became of it."}</CardDescription>
      </CardHeader>
      <CardContent>
        <Table aria-label="Asked for by teams">
          <TableHeader>
            <TableRow>
              <TableHead>Name</TableHead>
              <TableHead>For</TableHead>
              <TableHead>Checks</TableHead>
              <TableHead>State</TableHead>
              <TableHead>
                <span className="sr-only">Actions</span>
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.map((r) => {
              const status = STATUS[r.status] ?? { label: r.status, variant: "outline" as const };
              const team = teamName(r.team_id);
              return (
                <TableRow key={r.id} data-testid={`submission-${r.name}`}>
                  <TableCell>
                    {r.guardrail_id ? (
                      <Link href={`/guardrails/${r.guardrail_id}`} className="font-mono underline-offset-4 hover:underline">
                        {r.name}
                      </Link>
                    ) : (
                      <span className="font-mono">{r.name}</span>
                    )}
                    {r.note && <div className="text-xs text-muted-foreground">{r.note}</div>}
                  </TableCell>
                  <TableCell>
                    <Link href={`/teams/${r.team_id}`} className="underline-offset-4 hover:underline">
                      {team}
                    </Link>
                  </TableCell>
                  <TableCell className="max-w-72 text-muted-foreground">{describeGuardrail(r.summary as unknown as Guardrail)}</TableCell>
                  <TableCell>
                    <Badge variant={status.variant}>{status.label}</Badge>
                    <div className="text-xs text-muted-foreground">
                      {r.decision_note ?? `asked ${relative(r.submitted_at)}`}
                    </div>
                  </TableCell>
                  <TableCell className="text-right">
                    {r.status === "pending" &&
                      (admin ? (
                        <div className="flex justify-end gap-2">
                          <Button
                            size="sm"
                            onClick={() =>
                              confirm({
                                title: `Approve ${r.name} for ${team}?`,
                                body: "It is added and attached to the team, and applies to its requests from the next one.",
                                confirm: "Approve",
                                done: "Approved",
                                action: async () => {
                                  await data(api.POST("/admin/v1/guardrail_submissions/{id}/approve", { params: { path: { id: r.id } }, body: {} }));
                                  await refresh();
                                },
                              })
                            }
                          >
                            Approve
                          </Button>
                          <Button
                            size="sm"
                            variant="outline"
                            onClick={() => {
                              setNote("");
                              setDeclining(r);
                            }}
                          >
                            Decline
                          </Button>
                        </div>
                      ) : (
                        <Button
                          size="sm"
                          variant="outline"
                          onClick={() =>
                            confirm({
                              title: `Withdraw ${r.name}?`,
                              body: "It is no longer waiting, and its settings are dropped.",
                              confirm: "Withdraw",
                              done: "Withdrawn",
                              action: async () => {
                                await data(api.DELETE("/admin/v1/guardrail_submissions/{id}", { params: { path: { id: r.id } } }));
                                await refresh();
                              },
                            })
                          }
                        >
                          Withdraw
                        </Button>
                      ))}
                  </TableCell>
                </TableRow>
              );
            })}
          </TableBody>
        </Table>
      </CardContent>
      <Dialog open={declining !== null} onOpenChange={(o) => !o && setDeclining(null)}>
        <DialogContent className="sm:max-w-lg">
          <DialogHeader>
            <DialogTitle>Decline {declining?.name}?</DialogTitle>
            <DialogDescription>The team sees why.</DialogDescription>
          </DialogHeader>
          <form
            className="grid gap-4"
            onSubmit={async (e) => {
              e.preventDefault();
              if (!declining || !note.trim()) return;
              setBusy(true);
              try {
                await data(api.POST("/admin/v1/guardrail_submissions/{id}/decline", { params: { path: { id: declining.id } }, body: { note: note.trim() } }));
                toast.success("Declined");
                setDeclining(null);
                await refresh();
              } catch (err) {
                toast.error(err instanceof Error ? err.message : "Could not decline it.");
              } finally {
                setBusy(false);
              }
            }}
          >
            <Field id="d-why" label="Why">
              <Textarea id="d-why" rows={3} value={note} onChange={(e) => setNote(e.target.value)} />
            </Field>
            <div className="flex justify-end">
              <Button type="submit" variant="destructive" disabled={busy || !note.trim()}>
                {busy && <LoaderCircleIcon className="animate-spin" />} Decline
              </Button>
            </div>
          </form>
        </DialogContent>
      </Dialog>
      {dialog}
    </Card>
  );
}
