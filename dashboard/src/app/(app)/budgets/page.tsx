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
import { describeWindow, isMoney, PERIODS } from "@/lib/budgets";
import { money } from "@/lib/format";
import { useOrganizations } from "@/lib/organizations";

const amount = z.string().trim().refine((v) => v === "" || isMoney(v), { message: "Dollars, such as 250 or 12.50." });

const schema = z
  .object({
    name: z.string().trim().min(1, "Name the budget.").max(200, "At most 200 characters."),
    max_budget: amount,
    soft_budget: amount,
    period: z.string(),
    custom_period: z.string().trim(),
    timezone: z.string().trim(),
    organization_id: z.string(),
    per_session: z.boolean(),
  })
  .refine((v) => v.max_budget !== "" || v.soft_budget !== "", { path: ["max_budget"], message: "Give a limit, an alert line, or both." })
  .refine((v) => v.period !== "custom" || /^\d+(h|d|w|mo|y)$/.test(v.custom_period), {
    path: ["custom_period"],
    message: "A number and a unit: h, d, w, mo or y, such as 14d.",
  })
  .refine((v) => v.max_budget === "" || v.soft_budget === "" || Number(v.soft_budget) <= Number(v.max_budget), {
    path: ["soft_budget"],
    message: "At most the limit.",
  });
type Values = z.infer<typeof schema>;

const ZONES = typeof Intl.supportedValuesOf === "function" ? Intl.supportedValuesOf("timeZone") : ["UTC"];

function CreateBudget({ onDone }: { onDone: (id: string) => void }) {
  const { can, canAt } = useSession();
  const orgs = useOrganizations(can("organizations:read"));
  const instance = canAt("budgets:write", { type: "instance" });
  const writable = (orgs.data?.data ?? []).filter((o) => canAt("budgets:write", { type: "organization", id: o.id }));
  const form = useForm<Values>({
    resolver: zodResolver(schema),
    defaultValues: {
      name: "",
      max_budget: "",
      soft_budget: "",
      period: "1mo",
      custom_period: "",
      timezone: "UTC",
      organization_id: instance ? "" : (writable[0]?.id ?? ""),
      per_session: false,
    },
  });
  const { errors, isSubmitting } = form.formState;
  const period = form.watch("period");
  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={form.handleSubmit(async (v) => {
        const duration = v.period === "never" ? null : v.period === "custom" ? v.custom_period : v.period;
        try {
          const made = await data(
            api.POST("/admin/v1/budgets", {
              body: {
                name: v.name,
                max_budget: v.max_budget || null,
                soft_budget: v.soft_budget || null,
                duration,
                timezone: v.timezone || null,
                organization_id: v.organization_id || null,
                per_session: v.per_session,
              },
            }),
          );
          toast.success(`Created ${made.name}`);
          onDone(made.id);
        } catch (e) {
          toast.error(e instanceof Error ? e.message : "Could not create the budget.");
        }
      })}
    >
      <Field id="b-name" label="Name" error={errors.name?.message}>
        <Input autoFocus {...described("b-name", errors.name?.message)} {...form.register("name")} />
      </Field>
      <div className="grid gap-4 sm:grid-cols-2">
        <Field id="b-max" label="Limit (USD)" hint="Requests are refused past it. Empty: never refused." error={errors.max_budget?.message}>
          <Input inputMode="decimal" placeholder="250" {...described("b-max", errors.max_budget?.message, true)} {...form.register("max_budget")} />
        </Field>
        <Field id="b-soft" label="Alert at (USD)" hint="Alerts when crossed; refuses nothing." error={errors.soft_budget?.message}>
          <Input inputMode="decimal" placeholder="200" {...described("b-soft", errors.soft_budget?.message, true)} {...form.register("soft_budget")} />
        </Field>
      </div>
      <div className="grid gap-4 sm:grid-cols-2">
        <Field id="b-period" label="Starts again">
          <Controller
            control={form.control}
            name="period"
            render={({ field }) => (
              <Select value={field.value} onValueChange={field.onChange}>
                <SelectTrigger id="b-period">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {PERIODS.map((p) => (
                    <SelectItem key={p.value} value={p.value}>
                      {p.label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            )}
          />
        </Field>
        {period === "custom" ? (
          <Field id="b-custom" label="Every" error={errors.custom_period?.message}>
            <Input placeholder="14d" {...described("b-custom", errors.custom_period?.message)} {...form.register("custom_period")} />
          </Field>
        ) : (
          <Field id="b-zone" label="Time zone" hint="Whose midnight and month start it follows.">
            <Input list="b-zones" {...described("b-zone", undefined, true)} {...form.register("timezone")} />
            <datalist id="b-zones">
              {ZONES.map((z) => (
                <option key={z} value={z} />
              ))}
            </datalist>
          </Field>
        )}
      </div>
      {(orgs.data?.data.length ?? 0) > 0 && (
        <Field id="b-org" label="Organization" hint="An organization's budget can apply only to what is inside it.">
          <Controller
            control={form.control}
            name="organization_id"
            render={({ field }) => (
              <Select value={field.value || "none"} onValueChange={(v) => field.onChange(v === "none" ? "" : v)}>
                <SelectTrigger id="b-org" aria-describedby="b-org-hint">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {instance && <SelectItem value="none">The whole gateway</SelectItem>}
                  {(instance ? (orgs.data?.data ?? []) : writable).map((o) => (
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
      <div className="flex items-center gap-2">
        <Controller control={form.control} name="per_session" render={({ field }) => <Checkbox id="b-session" checked={field.value} onCheckedChange={(v) => field.onChange(v === true)} />} />
        <Label htmlFor="b-session">Each session on its own (by `metadata.session_id` or the x-llmvega-session-id header)</Label>
      </div>
      <div className="flex justify-end">
        <Button type="submit" disabled={isSubmitting}>
          {isSubmitting && <LoaderCircleIcon className="animate-spin" />} Create the budget
        </Button>
      </div>
    </form>
  );
}

export default function BudgetsPage() {
  const { can } = useSession();
  const router = useRouter();
  const queryClient = useQueryClient();
  const [cursors, setCursors] = useState<(string | undefined)[]>([undefined]);
  const [creating, setCreating] = useState(false);
  const cursor = cursors[cursors.length - 1];
  const orgs = useOrganizations(can("organizations:read"));
  const budgets = useQuery({
    queryKey: ["budgets", "list", cursor],
    queryFn: () => data(api.GET("/admin/v1/budgets", { params: { query: { limit: "50", ...(cursor ? { cursor } : {}) } } })),
    placeholderData: keepPreviousData,
  });
  const orgName = (id?: string | null) => (id ? (orgs.data?.data.find((o) => o.id === id)?.name ?? "An organization") : "The whole gateway");
  const write = can("budgets:write");

  return (
    <>
      <PageHeader
        title="Budgets"
        description="Spending limits, each applied to whatever it should limit: keys, people, teams, projects, organizations, customers or tags."
        actions={
          write && (
            <Button onClick={() => setCreating(true)}>
              <PlusIcon /> Create a budget
            </Button>
          )
        }
      />
      <ScopeNote permission="budgets:read" what="budgets" />
      {budgets.error ? (
        <ErrorState error={budgets.error} retry={() => budgets.refetch()} />
      ) : budgets.isPending ? (
        <Skeleton className="h-60" />
      ) : budgets.data.data.length === 0 ? (
        <EmptyState title="No budgets yet" action={write && <Button onClick={() => setCreating(true)}><PlusIcon /> Create a budget</Button>}>
          A budget is a limit and a window. Create one, then apply it to as many things as it should limit, each counted on its own.
        </EmptyState>
      ) : (
        <>
          <div className="rounded-lg border">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Name</TableHead>
                  <TableHead className="text-right">Limit</TableHead>
                  <TableHead className="text-right">Alert at</TableHead>
                  <TableHead>Window</TableHead>
                  <TableHead>Belongs to</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {budgets.data.data.map((b) => (
                  <TableRow key={b.id}>
                    <TableCell className="font-medium">
                      <Link href={`/budgets/${b.id}`} className="underline-offset-4 hover:underline">
                        {b.name}
                      </Link>
                      {b.per_session && (
                        <Badge variant="outline" className="ml-2">
                          Per session
                        </Badge>
                      )}
                      {b.temp_increase && b.temp_increase_expires_at && new Date(b.temp_increase_expires_at) > new Date() && (
                        <Badge variant="warning" className="ml-2">
                          +{money(b.temp_increase)} for now
                        </Badge>
                      )}
                    </TableCell>
                    <TableCell className="text-right tabular-nums">{b.max_budget ? money(b.max_budget) : <span className="text-muted-foreground">None</span>}</TableCell>
                    <TableCell className="text-right tabular-nums">{b.soft_budget ? money(b.soft_budget) : <span className="text-muted-foreground">—</span>}</TableCell>
                    <TableCell className="text-muted-foreground">{describeWindow(b.duration, b.timezone)}</TableCell>
                    <TableCell className="text-muted-foreground">{orgName(b.organization_id)}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
          <div className="flex justify-end gap-2">
            <Button variant="outline" size="sm" disabled={cursors.length === 1} onClick={() => setCursors((c) => c.slice(0, -1))}>
              Previous
            </Button>
            <Button variant="outline" size="sm" disabled={!budgets.data.has_more} onClick={() => setCursors((c) => [...c, budgets.data.next_cursor ?? undefined])}>
              Next
            </Button>
          </div>
        </>
      )}
      <Dialog open={creating} onOpenChange={setCreating}>
        <DialogContent className="sm:max-w-xl">
          <DialogHeader>
            <DialogTitle>Create a budget</DialogTitle>
            <DialogDescription>Apply it to what it should limit once it exists.</DialogDescription>
          </DialogHeader>
          <CreateBudget
            onDone={(id) => {
              setCreating(false);
              queryClient.invalidateQueries({ queryKey: ["budgets"] });
              router.push(`/budgets/${id}`);
            }}
          />
        </DialogContent>
      </Dialog>
    </>
  );
}
