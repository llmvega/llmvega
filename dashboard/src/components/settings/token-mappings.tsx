"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PlusIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { EntityPicker, type Entity } from "@/components/entity-picker";
import { described, Field } from "@/components/forms/field";
import { useTargetNames } from "@/components/guardrails/target-names";
import { ErrorState } from "@/components/states";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { relative } from "@/lib/format";

interface Mapping {
  id: string;
  issuer: string;
  subject: string;
  key_id: string;
  created_by: string;
  created_at: string;
}

/** A verified token from the identity provider, for one subject, acts as a key. */
export function TokenMappings() {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [adding, setAdding] = useState(false);
  const list = useQuery({
    queryKey: ["jwt-mappings"],
    queryFn: async () => (await data(api.GET("/admin/v1/jwt_key_mappings", { params: { query: { limit: "200" } } }))) as unknown as { data: Mapping[] },
  });
  const rows = list.data?.data ?? [];
  const names = useTargetNames(rows.map((m) => ({ target_type: "key", target_id: m.key_id })));
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["jwt-mappings"] });

  return (
    <Card id="tokens">
      <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-4">
        <div className="grid gap-1.5">
          <CardTitle>Token mappings</CardTitle>
          <CardDescription>A signed token from this gateway&apos;s identity provider, for one subject, acts as a key: its models, limits and budgets apply.</CardDescription>
        </div>
        {can("keys:write") && (
          <Button variant="outline" onClick={() => setAdding(true)}>
            <PlusIcon /> Map a subject
          </Button>
        )}
      </CardHeader>
      <CardContent>
        {list.error ? (
          <ErrorState error={list.error} retry={() => list.refetch()} />
        ) : rows.length === 0 ? (
          <p className="text-sm text-muted-foreground">No subjects are mapped to keys.</p>
        ) : (
          <Table aria-label="Token mappings">
            <TableHeader>
              <TableRow>
                <TableHead>Subject</TableHead>
                <TableHead>Issuer</TableHead>
                <TableHead>Acts as</TableHead>
                <TableHead>Added</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((m) => (
                <TableRow key={m.id} data-testid={`mapping-${m.subject}`}>
                  <TableCell className="font-mono">{m.subject}</TableCell>
                  <TableCell className="max-w-56 truncate text-muted-foreground">{m.issuer}</TableCell>
                  <TableCell>
                    <Link href={`/keys/${m.key_id}`} className="underline-offset-4 hover:underline">
                      {names.name("key", m.key_id)}
                    </Link>
                  </TableCell>
                  <TableCell className="text-muted-foreground">{relative(m.created_at)}</TableCell>
                  <TableCell className="text-right">
                    {can("keys:write") && (
                      <Button
                        variant="ghost"
                        size="icon"
                        aria-label={`Remove the mapping for ${m.subject}`}
                        onClick={() =>
                          confirm({
                            title: `Remove the mapping for ${m.subject}?`,
                            body: "Their tokens stop acting as the key at once.",
                            confirm: "Remove",
                            destructive: true,
                            done: "Mapping removed",
                            action: async () => {
                              await data(api.DELETE("/admin/v1/jwt_key_mappings/{id}", { params: { path: { id: m.id } } }));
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
      <Dialog open={adding} onOpenChange={setAdding}>
        <DialogContent className="sm:max-w-lg">
          <DialogHeader>
            <DialogTitle>Map a subject to a key</DialogTitle>
            <DialogDescription>Only for a gateway that accepts tokens from an identity provider.</DialogDescription>
          </DialogHeader>
          {adding && (
            <MappingForm
              onSaved={() => {
                setAdding(false);
                void refresh();
              }}
            />
          )}
        </DialogContent>
      </Dialog>
      {dialog}
    </Card>
  );
}

function MappingForm({ onSaved }: { onSaved: () => void }) {
  const [subject, setSubject] = useState("");
  const [key, setKey] = useState<Entity | null>(null);
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const subjectError = tried && !subject.trim() ? "The token's subject, as the provider sends it." : undefined;
  const keyError = tried && !key ? "Choose a key." : undefined;

  async function save() {
    setTried(true);
    if (!subject.trim() || !key) return;
    setBusy(true);
    try {
      await data(api.POST("/admin/v1/jwt_key_mappings", { body: { subject: subject.trim(), key_id: key.entity_id } }));
      toast.success("Subject mapped");
      onSaved();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not map the subject");
    } finally {
      setBusy(false);
    }
  }

  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={(e) => {
        e.preventDefault();
        void save();
      }}
    >
      <Field id="m-subject" label="Subject" error={subjectError}>
        <Input {...described("m-subject", subjectError)} value={subject} autoComplete="off" onChange={(e) => setSubject(e.target.value)} />
      </Field>
      <div className="grid gap-1">
        <EntityPicker value={key} onChange={setKey} types={["key"]} hideType idPrefix="m-key" />
        {keyError && (
          <p role="alert" className="text-xs text-destructive">
            {keyError}
          </p>
        )}
      </div>
      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />}
          Map
        </Button>
      </div>
    </form>
  );
}
