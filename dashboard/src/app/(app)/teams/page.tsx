"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { keepPreviousData, useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PlusIcon } from "lucide-react";
import Link from "next/link";
import { useRouter } from "next/navigation";
import { useState } from "react";
import { Controller, useForm } from "react-hook-form";
import { toast } from "sonner";
import { z } from "zod";
import { described, Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { ScopeNote } from "@/components/shell/scope-note";
import { useSession } from "@/lib/api/session";
import { useOrganizations } from "@/lib/organizations";
import { dateTime } from "@/lib/format";

const schema = z.object({
  name: z.string().trim().min(1, "Name the team.").max(200, "At most 200 characters."),
  organization_id: z.string(),
  models: z.array(z.string()),
  self_join: z.boolean(),
});
type Values = z.infer<typeof schema>;

function CreateTeam({ onDone }: { onDone: (id: string) => void }) {
  const orgs = useOrganizations();
  const form = useForm<Values>({ resolver: zodResolver(schema), defaultValues: { name: "", organization_id: "", models: [], self_join: false } });
  const { errors, isSubmitting } = form.formState;
  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={form.handleSubmit(async (v) => {
        try {
          const team = await data(
            api.POST("/admin/v1/teams", { body: { name: v.name, organization_id: v.organization_id || null, models: v.models, self_join: v.self_join } }),
          );
          toast.success(`Created ${team.name}`);
          onDone(team.id);
        } catch (e) {
          toast.error(e instanceof Error ? e.message : "Could not create the team.");
        }
      })}
    >
      <Field id="t-name" label="Name" error={errors.name?.message}>
        <Input autoFocus {...described("t-name", errors.name?.message)} {...form.register("name")} />
      </Field>
      {(orgs.data?.data.length ?? 0) > 0 && (
        <Field id="t-org" label="Organization" hint="Optional. Its models and budgets then apply to the team.">
          <Controller
            control={form.control}
            name="organization_id"
            render={({ field }) => (
              <Select value={field.value || "none"} onValueChange={(v) => field.onChange(v === "none" ? "" : v)}>
                <SelectTrigger id="t-org" aria-describedby="t-org-hint">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="none">None</SelectItem>
                  {orgs.data!.data.map((o) => (
                    <SelectItem key={o.id} value={o.id}>
                      {o.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            )}
          />
        </Field>
      )}
      <Field id="t-models" label="Models" hint="Model groups its members and keys may use. Empty: every model.">
        <Controller control={form.control} name="models" render={({ field }) => <ListInput id="t-models" value={field.value} onChange={field.onChange} describedBy="t-models-hint" />} />
      </Field>
      <div className="flex items-center gap-2">
        <Controller control={form.control} name="self_join" render={({ field }) => <Checkbox id="t-self" checked={field.value} onCheckedChange={(v) => field.onChange(v === true)} />} />
        <Label htmlFor="t-self">Members of its organization may join by themselves</Label>
      </div>
      <div className="flex justify-end">
        <Button type="submit" disabled={isSubmitting}>
          {isSubmitting && <LoaderCircleIcon className="animate-spin" />} Create the team
        </Button>
      </div>
    </form>
  );
}

export default function TeamsPage() {
  const { can } = useSession();
  const router = useRouter();
  const queryClient = useQueryClient();
  const [org, setOrg] = useState("");
  const [cursors, setCursors] = useState<(string | undefined)[]>([undefined]);
  const [creating, setCreating] = useState(false);
  const orgs = useOrganizations(can("organizations:read"));
  const cursor = cursors[cursors.length - 1];
  const teams = useQuery({
    queryKey: ["teams", "list", org, cursor],
    queryFn: () =>
      data(api.GET("/admin/v1/teams", { params: { query: { limit: "50", ...(org ? { organization_id: org } : {}), ...(cursor ? { cursor } : {}) } } })),
    placeholderData: keepPreviousData,
  });
  const orgName = (id?: string | null) => orgs.data?.data.find((o) => o.id === id)?.name;

  return (
    <>
      <PageHeader
        title="Teams"
        description="Groups of people whose keys, models, budgets and limits are managed together."
        actions={
          can("teams:write") && (
            <Button onClick={() => setCreating(true)}>
              <PlusIcon /> Create a team
            </Button>
          )
        }
      />
      <ScopeNote permission="teams:read" what="teams" />
      {(orgs.data?.data.length ?? 0) > 0 && (
        <Select
          value={org || "all"}
          onValueChange={(v) => {
            setOrg(v === "all" ? "" : v);
            setCursors([undefined]);
          }}
        >
          <SelectTrigger className="w-64" aria-label="Organization">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">Every organization</SelectItem>
            {orgs.data!.data.map((o) => (
              <SelectItem key={o.id} value={o.id}>
                {o.name}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      )}
      {teams.error ? (
        <ErrorState error={teams.error} retry={() => teams.refetch()} />
      ) : teams.isPending ? (
        <Skeleton className="h-60" />
      ) : teams.data.data.length === 0 ? (
        <EmptyState title="No teams yet" action={can("teams:write") && <Button onClick={() => setCreating(true)}><PlusIcon /> Create a team</Button>}>
          Teams group people, their keys and their spend.
        </EmptyState>
      ) : (
        <>
          <div className="rounded-lg border">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Name</TableHead>
                  <TableHead>Organization</TableHead>
                  <TableHead>Models</TableHead>
                  <TableHead>Status</TableHead>
                  <TableHead>Created</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {teams.data.data.map((t) => (
                  <TableRow key={t.id}>
                    <TableCell className="font-medium">
                      <Link href={`/teams/${t.id}`} className="underline-offset-4 hover:underline">
                        {t.name}
                      </Link>
                    </TableCell>
                    <TableCell className="text-muted-foreground">{t.organization_id ? (orgName(t.organization_id) ?? "—") : "None"}</TableCell>
                    <TableCell className="max-w-64 truncate text-muted-foreground">{t.models.length ? t.models.join(", ") : "Every model"}</TableCell>
                    <TableCell>{t.blocked ? <Badge variant="destructive">Blocked</Badge> : <Badge variant="success">Active</Badge>}</TableCell>
                    <TableCell className="text-muted-foreground">{dateTime(t.created_at)}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
          <div className="flex justify-end gap-2">
            <Button variant="outline" size="sm" disabled={cursors.length === 1} onClick={() => setCursors((c) => c.slice(0, -1))}>
              Previous
            </Button>
            <Button variant="outline" size="sm" disabled={!teams.data.has_more} onClick={() => setCursors((c) => [...c, teams.data.next_cursor ?? undefined])}>
              Next
            </Button>
          </div>
        </>
      )}
      <Dialog open={creating} onOpenChange={setCreating}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Create a team</DialogTitle>
            <DialogDescription>Add its members once it exists.</DialogDescription>
          </DialogHeader>
          <CreateTeam
            onDone={(id) => {
              setCreating(false);
              queryClient.invalidateQueries({ queryKey: ["teams"] });
              router.push(`/teams/${id}`);
            }}
          />
        </DialogContent>
      </Dialog>
    </>
  );
}
