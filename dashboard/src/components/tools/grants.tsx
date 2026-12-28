"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PlusIcon, Trash2Icon } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { EntityPicker, type Entity } from "@/components/entity-picker";
import { Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { ErrorState } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { ENTITY_LABEL, useNames } from "@/lib/entities";

const SUBJECTS = ["key", "team", "project", "organization", "user"] as const;

function Subject({ kind, id }: { kind: string; id: string }) {
  const name = useNames(kind, [id]);
  return (
    <span>
      <span className="text-muted-foreground">{ENTITY_LABEL[kind] ?? kind}:</span> {name(id)}
    </span>
  );
}

/**
 * Who may use an MCP server or a search tool, granted by the administrators of whatever is granted
 * it. `tools` narrows a server's grant to some of its tools.
 */
export function Grants({
  objectType,
  objectId,
  title,
  canGrant,
  toolSuggestions,
}: {
  objectType: "mcp_server" | "search_tool";
  /** A server's or a tool's name, or `group:<id>` for an access group's servers. */
  objectId: string;
  title?: string;
  canGrant: boolean;
  /** Offered when narrowing a server's grant to some tools; none for a search tool. */
  toolSuggestions?: string[];
}) {
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [adding, setAdding] = useState(false);
  const [subject, setSubject] = useState<Entity | null>(null);
  const [tools, setTools] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const key = ["object-permissions", objectType, objectId];
  const grants = useQuery({
    queryKey: key,
    queryFn: () => data(api.GET("/admin/v1/object_permissions", { params: { query: { object_type: objectType, object_id: objectId } } })),
  });
  const refresh = () => queryClient.invalidateQueries({ queryKey: key });

  async function grant() {
    if (!subject) return;
    setBusy(true);
    try {
      await data(
        api.POST("/admin/v1/object_permissions", {
          body: { subject_type: subject.entity_type, subject_id: subject.entity_id, object_type: objectType, object_id: objectId, tools },
        }),
      );
      toast.success("Granted");
      setAdding(false);
      setSubject(null);
      setTools([]);
      await refresh();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not grant it");
    } finally {
      setBusy(false);
    }
  }

  const rows = grants.data?.data ?? [];
  return (
    <Card>
      <CardHeader className="flex flex-row items-start justify-between gap-4">
        <div className="grid gap-1.5">
          <CardTitle>{title ?? "Who may use it"}</CardTitle>
          <CardDescription>Granted to a key, team, project, organization or person, by their administrators.</CardDescription>
        </div>
        {canGrant && !adding && (
          <Button variant="outline" size="sm" onClick={() => setAdding(true)}>
            <PlusIcon /> Grant
          </Button>
        )}
      </CardHeader>
      <CardContent className="grid gap-4">
        {adding && (
          <form
            className="grid gap-3 rounded-md border p-3"
            aria-label="Grant"
            onSubmit={(e) => {
              e.preventDefault();
              void grant();
            }}
          >
            <EntityPicker value={subject} onChange={setSubject} types={SUBJECTS} idPrefix={`grant-${objectType}`} />
            {toolSuggestions && (
              <Field id={`grant-${objectType}-tools`} label="Only these tools" hint="Leave empty for every tool it offers.">
                <ListInput id={`grant-${objectType}-tools`} value={tools} onChange={setTools} suggestions={toolSuggestions} describedBy={`grant-${objectType}-tools-hint`} />
              </Field>
            )}
            <div className="flex justify-end gap-2">
              <Button type="button" variant="ghost" onClick={() => setAdding(false)}>
                Cancel
              </Button>
              <Button type="submit" disabled={!subject || busy}>
                {busy && <LoaderCircleIcon className="animate-spin" />} Grant
              </Button>
            </div>
          </form>
        )}
        {grants.error ? (
          <ErrorState error={grants.error} retry={() => grants.refetch()} />
        ) : grants.isPending ? (
          <Skeleton className="h-16" />
        ) : rows.length === 0 ? (
          <p className="text-sm text-muted-foreground">Nobody is granted it yet.</p>
        ) : (
          <Table aria-label={title ?? "Grants"}>
            <TableHeader>
              <TableRow>
                <TableHead>Granted to</TableHead>
                {toolSuggestions && <TableHead>Tools</TableHead>}
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((g) => (
                <TableRow key={g.id} data-testid={`grant-${g.subject_type}-${g.subject_id}`}>
                  <TableCell>
                    <Subject kind={g.subject_type} id={g.subject_id} />
                  </TableCell>
                  {toolSuggestions && (
                    <TableCell>
                      {g.tools.length === 0 ? (
                        <span className="text-muted-foreground">Every tool</span>
                      ) : (
                        <div className="flex flex-wrap gap-1">
                          {g.tools.map((t) => (
                            <Badge key={t} variant="secondary" className="font-mono font-normal">
                              {t}
                            </Badge>
                          ))}
                        </div>
                      )}
                    </TableCell>
                  )}
                  <TableCell className="text-right">
                    {canGrant && (
                      <Button
                        variant="ghost"
                        size="icon"
                        aria-label="Take back this grant"
                        onClick={() =>
                          confirm({
                            title: "Take back this grant?",
                            body: "Whatever it was granted to can no longer use it, from the next request.",
                            confirm: "Take back",
                            destructive: true,
                            done: "Grant taken back",
                            action: async () => {
                              await data(api.DELETE("/admin/v1/object_permissions/{id}", { params: { path: { id: g.id } } }));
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
              ))}
            </TableBody>
          </Table>
        )}
      </CardContent>
      {dialog}
    </Card>
  );
}
