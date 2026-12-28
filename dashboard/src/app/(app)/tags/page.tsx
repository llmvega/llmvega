"use client";

import { useInfiniteQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PlusIcon } from "lucide-react";
import Link from "next/link";
import { useRouter } from "next/navigation";
import { useState } from "react";
import { toast } from "sonner";
import { described, Field } from "@/components/forms/field";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { relative } from "@/lib/format";
import { useOrganizations } from "@/lib/organizations";

type Tag = Schemas["Tag"];
const SHARED = "shared";

export default function TagsPage() {
  const { can } = useSession();
  const [adding, setAdding] = useState(false);
  const router = useRouter();
  const orgs = useOrganizations(can("organizations:read"));
  const orgName = (id?: string | null) => orgs.data?.data.find((o) => o.id === id)?.name ?? "An organization";
  const tags = useInfiniteQuery({
    queryKey: ["tags"],
    initialPageParam: undefined as string | undefined,
    queryFn: ({ pageParam }) => data(api.GET("/admin/v1/tags", { params: { query: { limit: "100", ...(pageParam ? { cursor: pageParam } : {}) } } })),
    getNextPageParam: (last) => (last.has_more ? (last.next_cursor ?? undefined) : undefined),
  });
  const rows = tags.data?.pages.flatMap((p) => p.data) ?? [];

  return (
    <div className="space-y-6">
      <PageHeader
        title="Tags"
        description="Names requests carry, in tags or metadata.tags, to count their spend apart and to give it budgets and limits. Registering one describes it; requests may carry any tag."
        actions={
          can("tags:write") && (
            <Button onClick={() => setAdding(true)}>
              <PlusIcon /> Register a tag
            </Button>
          )
        }
      />
      {tags.error ? (
        <ErrorState error={tags.error} retry={() => tags.refetch()} />
      ) : tags.isPending ? (
        <Skeleton className="h-48" />
      ) : rows.length === 0 ? (
        <EmptyState title="No tags registered">Register a tag to describe it and give it a budget. Its spend is counted either way.</EmptyState>
      ) : (
        <div className="rounded-lg border">
          <Table aria-label="Tags">
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>Description</TableHead>
                <TableHead>Belongs to</TableHead>
                <TableHead>Registered</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((t) => (
                <TableRow key={t.id} data-testid={`tag-${t.name}`}>
                  <TableCell>
                    <Link href={`/tags/${t.id}`} className="font-mono font-medium underline-offset-4 hover:underline">
                      {t.name}
                    </Link>
                  </TableCell>
                  <TableCell className="max-w-96 truncate text-muted-foreground">{t.description ?? ""}</TableCell>
                  <TableCell>{t.organization_id ? orgName(t.organization_id) : <Badge variant="secondary">Shared</Badge>}</TableCell>
                  <TableCell className="text-muted-foreground">{relative(t.created_at)}</TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}
      {tags.hasNextPage && (
        <div className="flex justify-center">
          <Button variant="outline" onClick={() => tags.fetchNextPage()} disabled={tags.isFetchingNextPage}>
            {tags.isFetchingNextPage && <LoaderCircleIcon className="animate-spin" />} More
          </Button>
        </div>
      )}
      <Dialog open={adding} onOpenChange={setAdding}>
        <DialogContent className="sm:max-w-lg">
          <DialogHeader>
            <DialogTitle>Register a tag</DialogTitle>
            <DialogDescription>The name must be the one requests carry.</DialogDescription>
          </DialogHeader>
          {adding && <TagForm onSaved={(t) => router.push(`/tags/${t.id}`)} />}
        </DialogContent>
      </Dialog>
    </div>
  );
}

function TagForm({ onSaved }: { onSaved: (t: Tag) => void }) {
  const { can, canAt } = useSession();
  const queryClient = useQueryClient();
  const shared = canAt("tags:write", { type: "instance" });
  const orgs = useOrganizations(can("organizations:read"));
  const [name, setName] = useState("");
  const [description, setDescription] = useState("");
  const [owner, setOwner] = useState<string>(shared ? SHARED : "");
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const nameError = tried && !name.trim() ? "Name the tag." : tried && name.trim().length > 200 ? "At most 200 characters." : undefined;
  const ownerError = tried && !owner ? "Choose the organization it belongs to." : undefined;

  async function save() {
    setTried(true);
    if (!name.trim() || name.trim().length > 200 || !owner) return;
    setBusy(true);
    try {
      const made = await data(
        api.POST("/admin/v1/tags", {
          body: { name: name.trim(), ...(description.trim() ? { description: description.trim() } : {}), ...(owner !== SHARED ? { organization_id: owner } : {}) } as never,
        }),
      );
      await queryClient.invalidateQueries({ queryKey: ["tags"] });
      toast.success("Tag registered");
      onSaved(made as unknown as Tag);
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not register the tag");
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
      <Field id="t-name" label="Name" error={nameError}>
        <Input {...described("t-name", nameError)} value={name} autoComplete="off" onChange={(e) => setName(e.target.value)} />
      </Field>
      <Field id="t-description" label="Description" hint="Optional. What requests with this tag are for.">
        <Textarea {...described("t-description", undefined, true)} value={description} onChange={(e) => setDescription(e.target.value)} />
      </Field>
      <Field id="t-owner" label="Belongs to" hint={owner === SHARED ? "Anyone who may read tags sees a shared tag." : undefined} error={ownerError}>
        <Select value={owner} onValueChange={setOwner}>
          <SelectTrigger id="t-owner" aria-invalid={!!ownerError}>
            <SelectValue placeholder="Choose an organization" />
          </SelectTrigger>
          <SelectContent>
            {shared && <SelectItem value={SHARED}>Shared by everyone</SelectItem>}
            {(orgs.data?.data ?? [])
              .filter((o) => canAt("tags:write", { type: "organization", id: o.id }))
              .map((o) => (
                <SelectItem key={o.id} value={o.id}>
                  {o.name}
                </SelectItem>
              ))}
          </SelectContent>
        </Select>
      </Field>
      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />} Register
        </Button>
      </div>
    </form>
  );
}
