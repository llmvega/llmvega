"use client";

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { STORE_BODIES, storeBodiesOf } from "@/components/forms/store-bodies";
import { ArrowLeftIcon, BanIcon, CircleCheckIcon, PencilIcon, RotateCwIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useParams, useRouter } from "next/navigation";
import { useState, type ReactNode } from "react";
import { toast } from "sonner";
import { KeyActionDialog, type KeyAction } from "@/components/keys/key-actions";
import { KeyForm, updateBody, valuesOf } from "@/components/keys/key-form";
import { displayName, masked, STATUS_BADGE, statusOf } from "@/components/keys/status";
import { SpendChart } from "@/components/overview/spend-chart";
import { RelatedLinks } from "@/components/related-links";
import { ErrorState } from "@/components/states";
import { EntityGuardrails } from "@/components/guardrails/entity-guardrails";
import { EntityLimits } from "@/components/limits/entity-limits";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { secondsToDuration } from "@/lib/durations";
import { count, dateTime, isoDay, money, relative } from "@/lib/format";
import { daysBetween, num, queryUsage } from "@/lib/usage";

function Detail({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="grid gap-0.5">
      <dt className="text-xs text-muted-foreground">{label}</dt>
      <dd className="text-sm break-words">{children}</dd>
    </div>
  );
}

function SpendCard({ keyId }: { keyId: string }) {
  const to = isoDay(new Date());
  const from = isoDay(new Date(Date.now() - 29 * 86_400_000));
  const usage = useQuery({
    queryKey: ["usage", "key", keyId, from, to],
    queryFn: () => queryUsage({ from, to, group_by: ["day"], metrics: ["spend", "requests", "failures", "total_tokens"], filters: { key: [keyId] } }),
  });
  const rows = usage.data?.rows ?? [];
  const byDay = new Map(rows.map((r) => [r.day, r]));
  const total = rows.reduce((t, r) => ({ spend: t.spend + num(r.spend), requests: t.requests + num(r.requests), tokens: t.tokens + num(r.total_tokens) }), { spend: 0, requests: 0, tokens: 0 });
  return (
    <Card>
      <CardHeader>
        <CardTitle>Spend</CardTitle>
        <CardDescription>
          The last 30 days:{" "}
          {usage.data ? (
            <span data-testid="key-spend-total">
              {money(total.spend)} over {count(total.requests)} requests and {count(total.tokens, { compact: true })} tokens
            </span>
          ) : (
            "…"
          )}
        </CardDescription>
      </CardHeader>
      <CardContent>
        {usage.error ? (
          <ErrorState error={usage.error} retry={() => usage.refetch()} />
        ) : usage.isPending ? (
          <Skeleton className="h-64" />
        ) : (
          <SpendChart points={daysBetween(from, to).map((day) => ({ day, spend: num(byDay.get(day)?.spend), requests: num(byDay.get(day)?.requests) }))} />
        )}
      </CardContent>
    </Card>
  );
}

export default function KeyPage() {
  const { id } = useParams<{ id: string }>();
  const router = useRouter();
  const queryClient = useQueryClient();
  const { can } = useSession();
  const [editing, setEditing] = useState(false);
  const [action, setAction] = useState<KeyAction | null>(null);

  const key = useQuery({ queryKey: ["key", id], queryFn: () => data(api.GET("/admin/v1/keys/{id}", { params: { path: { id } } })) });
  const save = useMutation({
    mutationFn: (body: Parameters<typeof updateBody>[0]) =>
      data(api.PATCH("/admin/v1/keys/{id}", { params: { path: { id } }, body: updateBody(body, valuesOf(key.data!)) })),
    onSuccess: (updated) => {
      queryClient.setQueryData(["key", id], updated);
      queryClient.invalidateQueries({ queryKey: ["keys"] });
      setEditing(false);
      toast.success("Saved");
    },
  });

  if (key.error) {
    return (
      <>
        <Back />
        <ErrorState error={key.error} retry={() => key.refetch()} />
      </>
    );
  }
  if (key.isPending) return <Skeleton className="h-96" />;

  const k = key.data;
  const status = statusOf(k);
  const deleted = status === "deleted";

  return (
    <>
      <Back />
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="space-y-1">
          <h1 className="flex flex-wrap items-center gap-3 text-2xl font-semibold tracking-tight">
            {displayName(k)} <Badge variant={STATUS_BADGE[status].variant}>{STATUS_BADGE[status].label}</Badge>
          </h1>
          <p className="font-mono text-sm text-muted-foreground">{masked(k)}</p>
          <RelatedLinks requests={`key_id=${k.id}`} usage={`key=${k.id}`} audit={{ href: `object_type=key&object_id=${k.id}`, label: "Its history" }} />
        </div>
        {!deleted && (
          <div className="flex flex-wrap gap-2">
            <Button variant="outline" onClick={() => setEditing((e) => !e)}>
              <PencilIcon /> {editing ? "Stop editing" : "Edit"}
            </Button>
            {k.blocked
              ? can("keys:write") && (
                  <Button variant="outline" onClick={() => setAction("unblock")}>
                    <CircleCheckIcon /> Unblock
                  </Button>
                )
              : (
                  <Button variant="outline" onClick={() => setAction("block")}>
                    <BanIcon /> Block
                  </Button>
                )}
            <Button variant="outline" onClick={() => setAction("rotate")}>
              <RotateCwIcon /> Rotate
            </Button>
            <Button variant="destructive" onClick={() => setAction("delete")}>
              <Trash2Icon /> Delete
            </Button>
          </div>
        )}
      </div>

      {editing && !deleted && (
        <Card>
          <CardHeader>
            <CardTitle>Edit</CardTitle>
            <CardDescription>Only what you change is sent.</CardDescription>
          </CardHeader>
          <CardContent>
            <KeyForm
              mode="edit"
              initial={valuesOf(k)}
              submitLabel="Save"
              onCancel={() => setEditing(false)}
              onSubmit={async (values) => {
                try {
                  await save.mutateAsync(values);
                } catch (e) {
                  toast.error(e instanceof Error ? e.message : "Could not save.");
                }
              }}
            />
          </CardContent>
        </Card>
      )}

      <Card>
        <CardHeader>
          <CardTitle>Settings</CardTitle>
        </CardHeader>
        <CardContent>
          <dl className="grid gap-4 sm:grid-cols-2 lg:grid-cols-3">
            <Detail label="Id">
              <span className="font-mono text-xs">{k.id}</span>
            </Detail>
            <Detail label="Models">{k.models.length ? k.models.join(", ") : "Every model its owner may use"}</Detail>
            <Detail label="Can">{k.scopes.join(", ")}</Detail>
            <Detail label="Belongs to">{k.user_id ? <span className="font-mono text-xs">user {k.user_id}</span> : "A service account"}</Detail>
            <Detail label="Team">{k.team_id ? <span className="font-mono text-xs">{k.team_id}</span> : "None"}</Detail>
            <Detail label="Created">
              {dateTime(k.created_at)} by <span className="font-mono text-xs">{k.created_by}</span>
            </Detail>
            <Detail label="Last used">
              <span title={dateTime(k.last_used_at)}>{relative(k.last_used_at)}</span>
            </Detail>
            <Detail label="Expires">{k.expires_at ? dateTime(k.expires_at) : "Never"}</Detail>
            <Detail label="Rotation">
              {k.rotation_interval_secs
                ? `Every ${secondsToDuration(k.rotation_interval_secs)}${k.next_rotation_at ? `, next ${dateTime(k.next_rotation_at)}` : ""}`
                : "By hand"}{" "}
              · rotated {k.rotation_count} {k.rotation_count === 1 ? "time" : "times"}
            </Detail>
            {k.previous_valid_until && new Date(k.previous_valid_until) > new Date() && (
              <Detail label="Previous secret works until">{dateTime(k.previous_valid_until)}</Detail>
            )}
            <Detail label="Allowed from">{k.allowed_ips.length ? k.allowed_ips.join(", ") : "Anywhere"}</Detail>
            {k.enforced_params.length > 0 && <Detail label="Required request fields">{k.enforced_params.join(", ")}</Detail>}
            <Detail label="Prompts and answers">{STORE_BODIES[storeBodiesOf(k.store_bodies)]}</Detail>
            <Detail label="Cache controls">{k.allowed_cache_controls ? k.allowed_cache_controls.join(", ") || "None" : "Any"}</Detail>
            {Object.keys((k.aliases ?? {}) as object).length > 0 && (
              <Detail label="Aliases">
                {Object.entries(k.aliases as Record<string, string>)
                  .map(([a, b]) => `${a} → ${b}`)
                  .join(", ")}
              </Detail>
            )}
            {deleted && <Detail label="Deleted">{dateTime(k.deleted_at)}</Detail>}
          </dl>
        </CardContent>
      </Card>

      <SpendCard keyId={k.id} />
      <EntityLimits entity={{ entity_type: "key", entity_id: k.id }} what="this key" />
      <EntityGuardrails type="key" id={k.id} what="this key" />

      <KeyActionDialog keyRow={action ? k : null} action={action} onClose={() => setAction(null)} onDeleted={() => router.push("/keys")} />
    </>
  );
}

function Back() {
  return (
    <Link href="/keys" className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
      <ArrowLeftIcon className="size-4" /> Keys
    </Link>
  );
}
