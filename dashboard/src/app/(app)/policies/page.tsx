"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PlusIcon } from "lucide-react";
import Link from "next/link";
import { useRouter } from "next/navigation";
import { useState } from "react";
import { toast } from "sonner";
import { described, Field } from "@/components/forms/field";
import { ResolvePanel } from "@/components/policies/resolve-panel";
import { bodyOfDraft, draftOf, VersionFields, type VersionDraft } from "@/components/policies/version-fields";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { describeConditions, type Policy } from "@/lib/policies";

const STANDALONE = "none";

function NewPolicy({ policies, onDone }: { policies: Policy[]; onDone: (id: string) => void }) {
  const [name, setName] = useState("");
  const [description, setDescription] = useState("");
  const [parent, setParent] = useState(STANDALONE);
  const [draft, setDraft] = useState<VersionDraft>(draftOf());
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const inherited = parent === STANDALONE ? null : (policies.find((p) => p.id === parent)?.guardrails ?? []);
  const nameError = tried && !/^[A-Za-z0-9_-]{1,64}$/.test(name) ? "Letters, digits, - and _, at most 64." : undefined;
  const emptyError = tried && draft.guardrails.length === 0 && parent === STANDALONE ? "Add a guardrail, or build on another policy." : undefined;

  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={async (e) => {
        e.preventDefault();
        setTried(true);
        if (!/^[A-Za-z0-9_-]{1,64}$/.test(name) || (draft.guardrails.length === 0 && parent === STANDALONE)) return;
        setBusy(true);
        try {
          const made = await data(
            api.POST("/admin/v1/policies", {
              body: { name, ...(description.trim() ? { description: description.trim() } : {}), ...(parent !== STANDALONE ? { parent_id: parent } : {}), ...bodyOfDraft(draft) },
            }),
          );
          toast.success("Policy made, and live");
          onDone(made.id);
        } catch (err) {
          toast.error(err instanceof Error ? err.message : "Could not make it.");
        } finally {
          setBusy(false);
        }
      }}
    >
      <div className="grid gap-4 sm:grid-cols-2">
        <Field id="p-name" label="Name" hint="Letters, digits, - and _." error={nameError}>
          <Input {...described("p-name", nameError, true)} value={name} onChange={(e) => setName(e.target.value)} autoComplete="off" />
        </Field>
        <Field id="p-parent" label="Builds on" hint="Its live version's guardrails apply too.">
          <Select value={parent} onValueChange={setParent}>
            <SelectTrigger id="p-parent" aria-describedby="p-parent-hint">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value={STANDALONE}>Nothing: it stands alone</SelectItem>
              {policies.map((p) => (
                <SelectItem key={p.id} value={p.id}>
                  {p.name}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </Field>
      </div>
      <Field id="p-description" label="What it is for" hint="Optional.">
        <Input id="p-description" aria-describedby="p-description-hint" value={description} onChange={(e) => setDescription(e.target.value)} />
      </Field>
      <VersionFields draft={draft} onChange={setDraft} inherited={inherited} error={emptyError} />
      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />} Make the policy
        </Button>
      </div>
    </form>
  );
}

export default function PoliciesPage() {
  const { canAt, can } = useSession();
  const router = useRouter();
  const queryClient = useQueryClient();
  const [making, setMaking] = useState(false);
  const policies = useQuery({ queryKey: ["policies"], queryFn: () => data(api.GET("/admin/v1/policies")) });
  const admin = canAt("guardrails:write", { type: "instance" });
  const list = policies.data?.data ?? [];
  const nameOf = (id?: string | null) => list.find((p) => p.id === id)?.name;

  return (
    <>
      <PageHeader
        title="Policies"
        description="Sets of guardrails with the conditions they apply under, kept as versions: publish a new one, compare, or roll back. Attach a policy where it should apply."
        actions={
          admin && (
            <Button onClick={() => setMaking(true)}>
              <PlusIcon /> New policy
            </Button>
          )
        }
      />
      {policies.error ? (
        <ErrorState error={policies.error} retry={() => policies.refetch()} />
      ) : policies.isPending ? (
        <Skeleton className="h-48" />
      ) : list.length === 0 ? (
        <EmptyState
          title="No policies yet"
          action={
            admin && (
              <Button onClick={() => setMaking(true)}>
                <PlusIcon /> New policy
              </Button>
            )
          }
        >
          A policy bundles guardrails, such as &ldquo;personal data and secrets, for chat with outside models&rdquo;, so they can be attached together and changed in one place.
        </EmptyState>
      ) : (
        <div className="rounded-lg border">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>Guardrails</TableHead>
                <TableHead>Applies to</TableHead>
                <TableHead>Version</TableHead>
                <TableHead className="text-right">Attached</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {list.map((p) => (
                <TableRow key={p.id} data-testid={`policy-${p.name}`}>
                  <TableCell>
                    <Link href={`/policies/${p.id}`} className="font-mono font-medium underline-offset-4 hover:underline">
                      {p.name}
                    </Link>
                    {p.parent_id && <div className="text-xs text-muted-foreground">Builds on {nameOf(p.parent_id) ?? "another policy"}</div>}
                    {p.description && <div className="text-xs text-muted-foreground">{p.description}</div>}
                  </TableCell>
                  <TableCell className="font-mono text-xs">{p.guardrails.join(", ") || "—"}</TableCell>
                  <TableCell className="text-muted-foreground">{describeConditions(p.conditions)}</TableCell>
                  <TableCell>
                    {p.live_version == null ? (
                      <Badge variant="outline">None live</Badge>
                    ) : (
                      <Badge variant="secondary">
                        Version {p.live_version}
                        {p.latest_version > p.live_version ? ` · ${p.latest_version - p.live_version} newer waiting` : ""}
                      </Badge>
                    )}
                  </TableCell>
                  <TableCell className="text-right">{p.attachments}</TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}
      {can("guardrails:read") && canAt("guardrails:read", { type: "instance" }) && <ResolvePanel />}
      <Dialog open={making} onOpenChange={setMaking}>
        <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-2xl">
          <DialogHeader>
            <DialogTitle>New policy</DialogTitle>
            <DialogDescription>Its first version is live at once, and applies wherever it is then attached.</DialogDescription>
          </DialogHeader>
          {making && (
            <NewPolicy
              policies={list}
              onDone={async (id) => {
                setMaking(false);
                await queryClient.invalidateQueries({ queryKey: ["policies"] });
                router.push(`/policies/${id}`);
              }}
            />
          )}
        </DialogContent>
      </Dialog>
    </>
  );
}
