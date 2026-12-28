"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowLeftIcon, ChartColumnIcon, LoaderCircleIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useParams, useRouter } from "next/navigation";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { described, Field } from "@/components/forms/field";
import { EntityLimits } from "@/components/limits/entity-limits";
import { RelatedLinks } from "@/components/related-links";
import { ErrorState } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { Textarea } from "@/components/ui/textarea";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { count, money, relative } from "@/lib/format";
import { useOrganizations } from "@/lib/organizations";
import { metadataText, readMetadata } from "@/lib/tags";

type Tag = Schemas["Tag"] & { last_30_days?: { spend: string; requests: number } };

export default function TagPage() {
  const { id } = useParams<{ id: string }>();
  const { can, canAt } = useSession();
  const router = useRouter();
  const { confirm, dialog } = useConfirm();
  const queryClient = useQueryClient();
  const orgs = useOrganizations(can("organizations:read"));
  const tag = useQuery({ queryKey: ["tag", id], queryFn: async () => (await data(api.GET("/admin/v1/tags/{id}", { params: { path: { id } } }))) as unknown as Tag });

  if (tag.error) return <ErrorState error={tag.error} retry={() => tag.refetch()} />;
  if (!tag.data) return <Skeleton className="h-64" />;
  const t = tag.data;
  const writable = t.organization_id ? canAt("tags:write", { type: "organization", id: t.organization_id }) : canAt("tags:write", { type: "instance" });
  const owner = t.organization_id ? (orgs.data?.data.find((o) => o.id === t.organization_id)?.name ?? "An organization") : undefined;

  return (
    <div className="space-y-6">
      <Link href="/tags" className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
        <ArrowLeftIcon className="size-4" /> Tags
      </Link>
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="space-y-1">
          <h1 className="font-mono text-2xl font-semibold tracking-tight">{t.name}</h1>
          <p className="text-sm text-muted-foreground">
            {owner ? `Belongs to ${owner}` : <Badge variant="secondary">Shared</Badge>} · registered {relative(t.created_at)} by {t.created_by}
          </p>
        </div>
        {writable && (
          <Button
            variant="outline"
            onClick={() =>
              confirm({
                title: `Take ${t.name} off the register?`,
                body: "What was spent under it stays recorded, and requests may still carry it. Budgets and limits on it stay until removed.",
                confirm: "Take it off",
                destructive: true,
                done: "Tag taken off the register",
                action: async () => {
                  await data(api.DELETE("/admin/v1/tags/{id}", { params: { path: { id: t.id } } }));
                  await queryClient.invalidateQueries({ queryKey: ["tags"] });
                  router.push("/tags");
                },
              })
            }
          >
            <Trash2Icon /> Take off the register
          </Button>
        )}
      </div>
      <RelatedLinks requests={`tag=${encodeURIComponent(t.name)}`} />

      <div className="grid gap-4 md:grid-cols-2">
        <Card>
          <CardHeader>
            <CardDescription>Spent in the last 30 days</CardDescription>
            <CardTitle className="text-3xl tabular-nums" data-testid="tag-spend">
              {money(t.last_30_days?.spend ?? "0")}
            </CardTitle>
          </CardHeader>
          <CardContent className="flex items-center justify-between text-sm text-muted-foreground">
            <span data-testid="tag-requests">{count(t.last_30_days?.requests ?? 0)} requests</span>
            {can("usage:read") && (
              <Link href={`/usage?tag=${encodeURIComponent(t.name)}`} className="inline-flex items-center gap-1 underline-offset-4 hover:text-foreground hover:underline">
                <ChartColumnIcon className="size-4" aria-hidden /> Its usage
              </Link>
            )}
          </CardContent>
        </Card>
        <Card>
          <CardHeader>
            <CardTitle>How requests carry it</CardTitle>
            <CardDescription>Either of these, in a request body:</CardDescription>
          </CardHeader>
          <CardContent>
            <pre className="overflow-x-auto rounded-md bg-muted p-3 font-mono text-xs">{`"tags": ["${t.name}"]\n"metadata": {"tags": ["${t.name}"]}`}</pre>
          </CardContent>
        </Card>
      </div>

      <Details tag={t} writable={writable} onSaved={(next) => queryClient.setQueryData(["tag", id], { ...t, ...next })} />
      <EntityLimits entity={{ entity_type: "tag", entity_id: t.name }} what="this tag" />
      {dialog}
    </div>
  );
}

function Details({ tag, writable, onSaved }: { tag: Tag; writable: boolean; onSaved: (t: Tag) => void }) {
  const [description, setDescription] = useState(tag.description ?? "");
  const [metadata, setMetadata] = useState(metadataText(tag.metadata));
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const metaError = tried ? readMetadata(metadata).error : undefined;
  const dirty = description !== (tag.description ?? "") || metadata !== metadataText(tag.metadata);

  async function save() {
    setTried(true);
    const meta = readMetadata(metadata);
    if (meta.error) return;
    setBusy(true);
    try {
      const saved = await data(api.PATCH("/admin/v1/tags/{id}", { params: { path: { id: tag.id } }, body: { description: description.trim(), metadata: meta.value } as never }));
      toast.success("Tag saved");
      onSaved(saved as unknown as Tag);
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not save the tag");
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle>About it</CardTitle>
        <CardDescription>For people reading reports. Its name cannot change, since requests carry it.</CardDescription>
      </CardHeader>
      <CardContent>
        <form
          className="grid gap-4"
          noValidate
          onSubmit={(e) => {
            e.preventDefault();
            void save();
          }}
        >
          <Field id="tag-description" label="Description">
            <Textarea {...described("tag-description")} value={description} disabled={!writable} onChange={(e) => setDescription(e.target.value)} />
          </Field>
          <Field id="tag-metadata" label="Metadata" hint="A JSON object, such as who to ask about it." error={metaError}>
            <Textarea
              {...described("tag-metadata", metaError, true)}
              className="font-mono text-xs"
              spellCheck={false}
              value={metadata}
              disabled={!writable}
              placeholder='{"owner": "search team"}'
              onChange={(e) => setMetadata(e.target.value)}
            />
          </Field>
          {writable && (
            <div className="flex justify-end">
              <Button type="submit" disabled={busy || !dirty}>
                {busy && <LoaderCircleIcon className="animate-spin" />} Save
              </Button>
            </div>
          )}
        </form>
      </CardContent>
    </Card>
  );
}
