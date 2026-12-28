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
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { dateTime } from "@/lib/format";

const schema = z.object({
  name: z.string().trim().min(1, "Name the organization.").max(200, "At most 200 characters."),
  models: z.array(z.string()),
});
type Values = z.infer<typeof schema>;

function CreateOrganization({ onDone }: { onDone: (id: string) => void }) {
  const form = useForm<Values>({ resolver: zodResolver(schema), defaultValues: { name: "", models: [] } });
  const { errors, isSubmitting } = form.formState;
  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={form.handleSubmit(async (v) => {
        try {
          const org = await data(api.POST("/admin/v1/organizations", { body: { name: v.name, models: v.models } }));
          toast.success(`Created ${org.name}`);
          onDone(org.id);
        } catch (e) {
          toast.error(e instanceof Error ? e.message : "Could not create the organization.");
        }
      })}
    >
      <Field id="o-name" label="Name" error={errors.name?.message}>
        <Input autoFocus {...described("o-name", errors.name?.message)} {...form.register("name")} />
      </Field>
      <Field id="o-models" label="Models" hint="Model groups its teams, keys and customers may use at most. Empty: every model.">
        <Controller control={form.control} name="models" render={({ field }) => <ListInput id="o-models" value={field.value} onChange={field.onChange} describedBy="o-models-hint" />} />
      </Field>
      <div className="flex justify-end">
        <Button type="submit" disabled={isSubmitting}>
          {isSubmitting && <LoaderCircleIcon className="animate-spin" />} Create the organization
        </Button>
      </div>
    </form>
  );
}

export default function OrganizationsPage() {
  const { canAt } = useSession();
  const router = useRouter();
  const queryClient = useQueryClient();
  const [cursors, setCursors] = useState<(string | undefined)[]>([undefined]);
  const [creating, setCreating] = useState(false);
  const cursor = cursors[cursors.length - 1];
  const orgs = useQuery({
    queryKey: ["organizations", "list", cursor],
    queryFn: () => data(api.GET("/admin/v1/organizations", { params: { query: { limit: "50", ...(cursor ? { cursor } : {}) } } })),
    placeholderData: keepPreviousData,
  });
  // Creating one is an instance administrator's job: an organization's admin cannot make another.
  const create = canAt("organizations:write", { type: "instance" });

  return (
    <>
      <PageHeader
        title="Organizations"
        description="The outermost groups: their models are the most their teams, keys and customers may use."
        actions={
          create && (
            <Button onClick={() => setCreating(true)}>
              <PlusIcon /> Create an organization
            </Button>
          )
        }
      />
      {orgs.error ? (
        <ErrorState error={orgs.error} retry={() => orgs.refetch()} />
      ) : orgs.isPending ? (
        <Skeleton className="h-60" />
      ) : orgs.data.data.length === 0 ? (
        <EmptyState title="No organizations yet" action={create && <Button onClick={() => setCreating(true)}><PlusIcon /> Create an organization</Button>}>
          Organizations hold teams and customers, and give each its own administrators.
        </EmptyState>
      ) : (
        <>
          <div className="rounded-lg border">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Name</TableHead>
                  <TableHead>Models</TableHead>
                  <TableHead>Status</TableHead>
                  <TableHead>Created</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {orgs.data.data.map((o) => (
                  <TableRow key={o.id}>
                    <TableCell className="font-medium">
                      <Link href={`/organizations/${o.id}`} className="underline-offset-4 hover:underline">
                        {o.name}
                      </Link>
                    </TableCell>
                    <TableCell className="max-w-64 truncate text-muted-foreground">{o.models.length ? o.models.join(", ") : "Every model"}</TableCell>
                    <TableCell>{o.blocked ? <Badge variant="destructive">Blocked</Badge> : <Badge variant="success">Active</Badge>}</TableCell>
                    <TableCell className="text-muted-foreground">{dateTime(o.created_at)}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
          <div className="flex justify-end gap-2">
            <Button variant="outline" size="sm" disabled={cursors.length === 1} onClick={() => setCursors((c) => c.slice(0, -1))}>
              Previous
            </Button>
            <Button variant="outline" size="sm" disabled={!orgs.data.has_more} onClick={() => setCursors((c) => [...c, orgs.data.next_cursor ?? undefined])}>
              Next
            </Button>
          </div>
        </>
      )}
      <Dialog open={creating} onOpenChange={setCreating}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Create an organization</DialogTitle>
            <DialogDescription>Add its people and teams once it exists.</DialogDescription>
          </DialogHeader>
          <CreateOrganization
            onDone={(id) => {
              setCreating(false);
              queryClient.invalidateQueries({ queryKey: ["organizations"] });
              router.push(`/organizations/${id}`);
            }}
          />
        </DialogContent>
      </Dialog>
    </>
  );
}
