"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowLeftIcon, BanIcon, CircleCheckIcon, PencilIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useParams, useRouter } from "next/navigation";
import { useState } from "react";
import { useConfirm } from "@/components/confirm";
import { CustomerForm, scopeOf } from "@/components/customers/customer-form";
import { EntityLimits } from "@/components/limits/entity-limits";
import { RelatedLinks } from "@/components/related-links";
import { EraseRequests } from "@/components/requests/erase-requests";
import { ErrorState } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Skeleton } from "@/components/ui/skeleton";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { dateTime } from "@/lib/format";
import { useOrganizations } from "@/lib/organizations";

export default function CustomerPage() {
  const { id } = useParams<{ id: string }>();
  const { can, canAt } = useSession();
  const router = useRouter();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [editing, setEditing] = useState(false);
  const orgs = useOrganizations(can("organizations:read"));
  const customer = useQuery({ queryKey: ["customers", "one", id], queryFn: () => data(api.GET("/admin/v1/customers/{id}", { params: { path: { id } } })) });

  if (customer.error) return <ErrorState error={customer.error} retry={() => customer.refetch()} />;
  if (!customer.data) return <Skeleton className="h-64" />;
  const c = customer.data;
  const label = c.name || c.external_id;
  const org = c.organization_id ? orgs.data?.data.find((o) => o.id === c.organization_id) : undefined;
  const write = canAt("customers:write", scopeOf(c.organization_id));
  const erase = canAt("requests:delete", scopeOf(c.organization_id));
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["customers"] });
  const ext = encodeURIComponent(c.external_id);

  return (
    <div className="space-y-6">
      <Link href="/customers" className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
        <ArrowLeftIcon className="size-4" /> Customers
      </Link>
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="space-y-1">
          <h1 className="flex items-center gap-2 text-2xl font-semibold tracking-tight">
            {label} {c.blocked && <Badge variant="destructive">Blocked</Badge>}
          </h1>
          <p className="text-sm text-muted-foreground">
            <span className="font-mono">{c.external_id}</span> ·{" "}
            {org ? (
              <>
                in{" "}
                <Link href={`/organizations/${org.id}`} className="underline-offset-4 hover:underline">
                  {org.name}
                </Link>
              </>
            ) : c.organization_id ? (
              "in an organization"
            ) : (
              "not in an organization"
            )}{" "}
            · added {dateTime(c.created_at)}
          </p>
          <RelatedLinks requests={`end_user=${ext}`} usage={`customer=${ext}`} audit={{ href: `object_type=customer&object_id=${c.id}`, label: "Its history" }} />
        </div>
        {(write || erase) && (
          <div className="flex flex-wrap gap-2">
            {erase && <EraseRequests target={{ end_user: c.external_id }} label={label} />}
            {write && (
            <>
            <Button variant="outline" onClick={() => setEditing(true)}>
              <PencilIcon /> Edit
            </Button>
            <Button
              variant="outline"
              onClick={() =>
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
            </Button>
            <Button
              variant="destructive"
              onClick={() =>
                confirm({
                  title: `Delete ${label}?`,
                  body: "Its models, regions and blocked flag go with it. Its past usage stays in the records.",
                  confirm: "Delete",
                  destructive: true,
                  done: "Deleted",
                  action: async () => {
                    await data(api.DELETE("/admin/v1/customers/{id}", { params: { path: { id: c.id } } }));
                    await refresh();
                    router.push("/customers");
                  },
                })
              }
            >
              <Trash2Icon /> Delete
            </Button>
            </>
            )}
          </div>
        )}
      </div>

      <Card>
        <CardHeader>
          <CardTitle>What it may use</CardTitle>
          <CardDescription>Applied to every request that names this customer, from the next one.</CardDescription>
        </CardHeader>
        <CardContent className="grid gap-3 text-sm sm:grid-cols-2">
          <div>
            <div className="text-muted-foreground">Models</div>
            <div data-testid="customer-models">{c.models.length ? c.models.join(", ") : "Every model its organization allows"}</div>
          </div>
          <div>
            <div className="text-muted-foreground">Regions</div>
            <div data-testid="customer-regions">{c.allowed_regions.length ? c.allowed_regions.join(", ") : "Anywhere"}</div>
          </div>
        </CardContent>
      </Card>
      <EntityLimits entity={{ entity_type: "customer", entity_id: c.external_id, organization_id: c.organization_id }} what="this customer" />

      <Dialog open={editing} onOpenChange={setEditing}>
        {editing && (
          <DialogContent className="sm:max-w-2xl">
            <DialogHeader>
              <DialogTitle>Edit {label}</DialogTitle>
              <DialogDescription>Changes apply from the next request that names it.</DialogDescription>
            </DialogHeader>
            <CustomerForm
              orgs={[]}
              defaultOrg={c.organization_id ?? ""}
              current={c}
              onDone={() => {
                setEditing(false);
                refresh();
              }}
            />
          </DialogContent>
        )}
      </Dialog>
      {dialog}
    </div>
  );
}
