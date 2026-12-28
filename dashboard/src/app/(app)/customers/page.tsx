"use client";

import { keepPreviousData, useQuery, useQueryClient } from "@tanstack/react-query";
import { BanIcon, CircleCheckIcon, EllipsisIcon, PencilIcon, PlusIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useRouter, useSearchParams } from "next/navigation";
import { Suspense, useState } from "react";
import { useConfirm } from "@/components/confirm";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { dateTime } from "@/lib/format";
import { useOrganizations } from "@/lib/organizations";
import { CustomerForm, scopeOf } from "@/components/customers/customer-form";

type Customer = Schemas["Customer"];

function Customers() {
  const { can, canAt } = useSession();
  const router = useRouter();
  const params = useSearchParams();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const org = params.get("organization") ?? "";
  const [cursors, setCursors] = useState<(string | undefined)[]>([undefined]);
  const [editing, setEditing] = useState<Customer | "new" | null>(null);
  const cursor = cursors[cursors.length - 1];
  const orgs = useOrganizations(can("organizations:read"));
  const customers = useQuery({
    queryKey: ["customers", "list", org, cursor],
    queryFn: () => data(api.GET("/admin/v1/customers", { params: { query: { limit: "50", ...(org ? { organization_id: org } : {}), ...(cursor ? { cursor } : {}) } } })),
    placeholderData: keepPreviousData,
  });
  const orgList = orgs.data?.data ?? [];
  const orgName = (id?: string | null) => (id ? (orgList.find((o) => o.id === id)?.name ?? "—") : "None");
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["customers"] });
  const writableOrgs = orgList.filter((o) => canAt("customers:write", { type: "organization", id: o.id }));
  const create = canAt("customers:write", { type: "instance" }) || writableOrgs.length > 0;

  return (
    <>
      <PageHeader
        title="Customers"
        description="Your own customers, as your callers name them on each request, with the models and regions each may use."
        actions={
          create && (
            <Button onClick={() => setEditing("new")}>
              <PlusIcon /> Add a customer
            </Button>
          )
        }
      />
      {orgList.length > 0 && (
        <Select
          value={org || "all"}
          onValueChange={(v) => {
            setCursors([undefined]);
            router.replace(v === "all" ? "/customers" : `/customers?organization=${v}`);
          }}
        >
          <SelectTrigger className="w-64" aria-label="Organization">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">Every organization</SelectItem>
            {orgList.map((o) => (
              <SelectItem key={o.id} value={o.id}>
                {o.name}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      )}
      {customers.error ? (
        <ErrorState error={customers.error} retry={() => customers.refetch()} />
      ) : customers.isPending ? (
        <Skeleton className="h-60" />
      ) : customers.data.data.length === 0 ? (
        <EmptyState title="No customers yet" action={create && <Button onClick={() => setEditing("new")}><PlusIcon /> Add a customer</Button>}>
          Callers name a customer by sending its ID as `user`. Requests for one not added here are served without a customer&apos;s limits, unless this gateway adds customers as they appear.
        </EmptyState>
      ) : (
        <>
          <div className="rounded-lg border">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Customer</TableHead>
                  <TableHead>Organization</TableHead>
                  <TableHead>Models</TableHead>
                  <TableHead>Regions</TableHead>
                  <TableHead>Status</TableHead>
                  <TableHead>Added</TableHead>
                  <TableHead>
                    <span className="sr-only">Actions</span>
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {customers.data.data.map((c) => {
                  const label = c.name || c.external_id;
                  return (
                    <TableRow key={c.id} data-testid={`customer-${c.external_id}`}>
                      <TableCell>
                        <Link href={`/customers/${c.id}`} className="underline-offset-4 hover:underline">
                          {c.name && <div className="font-medium">{c.name}</div>}
                          <div className={c.name ? "font-mono text-xs text-muted-foreground" : "font-mono text-sm"}>{c.external_id}</div>
                        </Link>
                      </TableCell>
                      <TableCell className="text-muted-foreground">{orgName(c.organization_id)}</TableCell>
                      <TableCell className="max-w-48 truncate text-muted-foreground">{c.models.length ? c.models.join(", ") : "Every model"}</TableCell>
                      <TableCell className="max-w-48 truncate text-muted-foreground">{c.allowed_regions.length ? c.allowed_regions.join(", ") : "Anywhere"}</TableCell>
                      <TableCell>{c.blocked ? <Badge variant="destructive">Blocked</Badge> : <Badge variant="success">Active</Badge>}</TableCell>
                      <TableCell className="text-muted-foreground">{dateTime(c.created_at)}</TableCell>
                      <TableCell className="text-right">
                        {canAt("customers:write", scopeOf(c.organization_id)) && (
                          <DropdownMenu>
                            <DropdownMenuTrigger asChild>
                              <Button variant="ghost" size="icon" aria-label={`Actions for ${c.external_id}`}>
                                <EllipsisIcon />
                              </Button>
                            </DropdownMenuTrigger>
                            <DropdownMenuContent align="end">
                              <DropdownMenuItem onSelect={() => setEditing(c)}>
                                <PencilIcon /> Edit
                              </DropdownMenuItem>
                              <DropdownMenuItem
                                onSelect={() =>
                                  confirm({
                                    title: c.blocked ? `Unblock ${label}?` : `Block ${label}?`,
                                    body: c.blocked ? "Requests for this customer are served again." : "Every request that names this customer is refused until it is unblocked.",
                                    confirm: c.blocked ? "Unblock" : "Block",
                                    done: c.blocked ? "Unblocked" : "Blocked",
                                    action: async () => {
                                      await data(api.PATCH("/admin/v1/customers/{id}", { params: { path: { id: c.id } }, body: { blocked: !c.blocked } }));
                                      refresh();
                                    },
                                  })
                                }
                              >
                                {c.blocked ? <CircleCheckIcon /> : <BanIcon />} {c.blocked ? "Unblock" : "Block"}
                              </DropdownMenuItem>
                              <DropdownMenuSeparator />
                              <DropdownMenuItem
                                variant="destructive"
                                onSelect={() =>
                                  confirm({
                                    title: `Delete ${label}?`,
                                    body: "Its models, regions and blocked flag go with it. Its past usage stays in the records.",
                                    confirm: "Delete",
                                    destructive: true,
                                    done: "Deleted",
                                    action: async () => {
                                      await data(api.DELETE("/admin/v1/customers/{id}", { params: { path: { id: c.id } } }));
                                      refresh();
                                    },
                                  })
                                }
                              >
                                <Trash2Icon /> Delete
                              </DropdownMenuItem>
                            </DropdownMenuContent>
                          </DropdownMenu>
                        )}
                      </TableCell>
                    </TableRow>
                  );
                })}
              </TableBody>
            </Table>
          </div>
          <div className="flex justify-end gap-2">
            <Button variant="outline" size="sm" disabled={cursors.length === 1} onClick={() => setCursors((c) => c.slice(0, -1))}>
              Previous
            </Button>
            <Button variant="outline" size="sm" disabled={!customers.data.has_more} onClick={() => setCursors((c) => [...c, customers.data.next_cursor ?? undefined])}>
              Next
            </Button>
          </div>
        </>
      )}
      <Dialog open={editing !== null} onOpenChange={(open) => !open && setEditing(null)}>
        {editing && (
          <DialogContent className="sm:max-w-2xl">
            <DialogHeader>
              <DialogTitle>{editing === "new" ? "Add a customer" : `Edit ${editing.name || editing.external_id}`}</DialogTitle>
              <DialogDescription>Changes apply from the next request that names it.</DialogDescription>
            </DialogHeader>
            <CustomerForm
              orgs={canAt("customers:write", { type: "instance" }) ? orgList : writableOrgs}
              defaultOrg={org || (canAt("customers:write", { type: "instance" }) ? "" : (writableOrgs[0]?.id ?? ""))}
              current={editing === "new" ? undefined : editing}
              onDone={() => {
                setEditing(null);
                refresh();
              }}
            />
          </DialogContent>
        )}
      </Dialog>
      {dialog}
    </>
  );
}

export default function CustomersPage() {
  return (
    <Suspense fallback={<Skeleton className="h-60" />}>
      <Customers />
    </Suspense>
  );
}
