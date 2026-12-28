"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowLeftIcon, PencilIcon, PlusIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useParams, useRouter } from "next/navigation";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { AttachDialog, type TargetType } from "@/components/guardrails/attach-dialog";
import { GuardrailForm } from "@/components/guardrails/guardrail-form";
import { targetHref, useTargetNames } from "@/components/guardrails/target-names";
import { TestPanel } from "@/components/guardrails/test-panel";
import { ErrorState } from "@/components/states";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { relative } from "@/lib/format";
import { bodyOf, describeGuardrail, describeReach, formOf, PHASE_LABEL, type Guardrail, type GuardrailAttachment } from "@/lib/guardrails";

export default function GuardrailPage() {
  const { id } = useParams<{ id: string }>();
  const router = useRouter();
  const queryClient = useQueryClient();
  const { can, canAt } = useSession();
  const { confirm, dialog } = useConfirm();
  const [editing, setEditing] = useState(false);
  const [attaching, setAttaching] = useState(false);
  const guardrail = useQuery({
    queryKey: ["guardrail", id],
    queryFn: async () => (await data(api.GET("/admin/v1/guardrails/{id}", { params: { path: { id } } }))) as unknown as Guardrail,
  });
  const attachments = useQuery({
    queryKey: ["guardrail-attachments"],
    queryFn: async () => (await data(api.GET("/admin/v1/guardrail_attachments"))) as unknown as { data: GuardrailAttachment[] },
  });
  const g = guardrail.data;
  const mine = (attachments.data?.data ?? []).filter((a) => g && a.guardrail === g.name);
  const names = useTargetNames(mine);
  const admin = canAt("guardrails:write", { type: "instance" });

  const back = (
    <Link href="/guardrails" className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
      <ArrowLeftIcon className="size-4" /> Guardrails
    </Link>
  );
  if (guardrail.error)
    return (
      <>
        {back}
        <ErrorState error={guardrail.error} retry={() => guardrail.refetch()} />
      </>
    );
  if (!g)
    return (
      <>
        {back}
        <Skeleton className="h-80" />
      </>
    );

  const types: TargetType[] = admin ? ["key", "team", "project", "organization", "model", "tag"] : ["key", "team", "project", "organization"];
  const refresh = () => Promise.all([queryClient.invalidateQueries({ queryKey: ["guardrail", id] }), queryClient.invalidateQueries({ queryKey: ["guardrails"] })]);

  return (
    <>
      {back}
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="space-y-1">
          <h1 className="font-mono text-2xl font-semibold tracking-tight">{g.name}</h1>
          <p className="text-sm text-muted-foreground">{describeGuardrail(g)}</p>
          <div className="flex flex-wrap gap-1">
            {g.enabled === false ? <Badge variant="outline">Off</Badge> : <Badge variant="secondary">On</Badge>}
            {g.breaker_open && <Badge variant="destructive">Skipped: failing</Badge>}
            {g.source === "file" && <Badge variant="outline">Configuration file</Badge>}
          </div>
        </div>
        {admin && g.source === "api" && !editing && (
          <div className="flex gap-2">
            <Button variant="outline" onClick={() => setEditing(true)}>
              <PencilIcon /> Edit
            </Button>
            <Button
              variant="outline"
              onClick={() =>
                confirm({
                  title: `Remove ${g.name}?`,
                  body: "It stops applying everywhere at once, and its attachments go with it. Policies naming it keep the name, and it applies nowhere until one is added again.",
                  confirm: "Remove",
                  destructive: true,
                  done: "Removed",
                  action: async () => {
                    await data(api.DELETE("/admin/v1/guardrails/{id}", { params: { path: { id } } }));
                    await queryClient.invalidateQueries({ queryKey: ["guardrails"] });
                    router.push("/guardrails");
                  },
                })
              }
            >
              <Trash2Icon /> Remove
            </Button>
          </div>
        )}
      </div>
      {g.source === "file" && (
        <Alert>
          <AlertDescription>This guardrail is set in the configuration file, and changed there. It can be tried and attached here.</AlertDescription>
        </Alert>
      )}

      {editing ? (
        <Card>
          <CardHeader>
            <CardTitle>Edit</CardTitle>
            <CardDescription>Saving replaces its settings on every instance.</CardDescription>
          </CardHeader>
          <CardContent>
            <GuardrailForm
              initial={formOf(g)}
              editing
              submitLabel="Save"
              submit={async (f) => {
                try {
                  await data(api.PUT("/admin/v1/guardrails/{id}", { params: { path: { id } }, body: bodyOf(f) }));
                  await refresh();
                  toast.success("Saved");
                  setEditing(false);
                } catch (e) {
                  toast.error(e instanceof Error ? e.message : "Could not save it.");
                }
              }}
            />
            <Button variant="ghost" className="mt-2" onClick={() => setEditing(false)}>
              Cancel
            </Button>
          </CardContent>
        </Card>
      ) : (
        <Card>
          <CardHeader>
            <CardTitle>How it is set up</CardTitle>
          </CardHeader>
          <CardContent>
            <dl className="grid grid-cols-[minmax(10rem,auto)_1fr] gap-x-6 gap-y-2 text-sm">
              <dt className="text-muted-foreground">Applies by itself to</dt>
              <dd>{describeReach(g)}</dd>
              <dt className="text-muted-foreground">Looks</dt>
              <dd>{(g.phases ?? ["pre_call"]).map((p) => PHASE_LABEL[p]).join(", ")}</dd>
              {g.kind === "webhook" && (
                <>
                  <dt className="text-muted-foreground">Address</dt>
                  <dd className="break-all font-mono text-xs">{g.url}</dd>
                  <dt className="text-muted-foreground">Time limit</dt>
                  <dd>
                    {g.timeout_ms} ms, then {g.on_error === "block" ? "blocks the request" : "lets the request through"}
                  </dd>
                  <dt className="text-muted-foreground">Headers</dt>
                  <dd>{Object.keys(g.headers ?? {}).join(", ") || "—"} (values hidden)</dd>
                  <dt className="text-muted-foreground">Signed</dt>
                  <dd>{g.signing_secret ? "Yes" : "No"}</dd>
                </>
              )}
              {g.phases?.includes("post_call") && (
                <>
                  <dt className="text-muted-foreground">Streams</dt>
                  <dd>{g.stream_mode === "hold" ? "Held a window at a time until checked" : "Let through, cut off on a block"}</dd>
                </>
              )}
            </dl>
          </CardContent>
        </Card>
      )}

      {admin && g.enabled !== false && <TestPanel id={id} phases={g.phases?.length ? g.phases : ["pre_call"]} />}

      <Card>
        <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-4">
          <div className="grid gap-1.5">
            <CardTitle>Attached to</CardTitle>
            <CardDescription>Requests through these, besides those it applies to by itself.</CardDescription>
          </div>
          {can("guardrails:write") && (
            <Button variant="outline" onClick={() => setAttaching(true)}>
              <PlusIcon /> Attach
            </Button>
          )}
        </CardHeader>
        <CardContent>
          {mine.length === 0 ? (
            <p className="text-sm text-muted-foreground">Not attached to anything you may see.</p>
          ) : (
            <Table aria-label="Attached to">
              <TableHeader>
                <TableRow>
                  <TableHead>What</TableHead>
                  <TableHead>When</TableHead>
                  <TableHead>
                    <span className="sr-only">Actions</span>
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {mine.map((a) => {
                  const href = targetHref(a.target_type, a.target_id);
                  const label = names.label(a.target_type, a.target_id);
                  return (
                    <TableRow key={a.id}>
                      <TableCell>
                        {href ? (
                          <Link href={href} className="underline-offset-4 hover:underline">
                            {label}
                          </Link>
                        ) : (
                          label
                        )}
                      </TableCell>
                      <TableCell className="text-muted-foreground">{relative(a.created_at)}</TableCell>
                      <TableCell className="text-right">
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Detach from ${label}`}
                          onClick={() =>
                            confirm({
                              title: `Detach from ${label}?`,
                              body: "It stops applying there from the next request.",
                              confirm: "Detach",
                              destructive: true,
                              done: "Detached",
                              action: async () => {
                                await data(api.DELETE("/admin/v1/guardrail_attachments/{id}", { params: { path: { id: a.id } } }));
                                await queryClient.invalidateQueries({ queryKey: ["guardrail-attachments"] });
                              },
                            })
                          }
                        >
                          <Trash2Icon />
                        </Button>
                      </TableCell>
                    </TableRow>
                  );
                })}
              </TableBody>
            </Table>
          )}
        </CardContent>
      </Card>
      <AttachDialog
        open={attaching}
        onOpenChange={setAttaching}
        title={`Attach ${g.name}`}
        description="It applies to requests through what you choose, on every instance, from the next request."
        types={types}
        attach={async (target_type, target_id) => {
          await data(api.POST("/admin/v1/guardrail_attachments", { body: { guardrail: g.name, target_type, target_id } }));
          await queryClient.invalidateQueries({ queryKey: ["guardrail-attachments"] });
        }}
      />
      {dialog}
    </>
  );
}
