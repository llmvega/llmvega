"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowLeftIcon, LoaderCircleIcon, PlusIcon, RotateCcwIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useParams, useRouter } from "next/navigation";
import { useState } from "react";
import { useForm } from "react-hook-form";
import { toast } from "sonner";
import { z } from "zod";
import { useConfirm } from "@/components/confirm";
import { EntityPicker, type Entity } from "@/components/entity-picker";
import { described, Field } from "@/components/forms/field";
import { Meter } from "@/components/meter";
import { ErrorState } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { describeWindow, effectiveLimit, isMoney } from "@/lib/budgets";
import { BUDGET_TYPES, ENTITY_LABEL, entityHref, useNames } from "@/lib/entities";
import { dateTime, money, relative } from "@/lib/format";

type Budget = Schemas["Budget"];
type Assignment = Schemas["BudgetAssignment"];

const amount = z.string().trim().refine((v) => v === "" || isMoney(v), { message: "Dollars, such as 250 or 12.50." });

const settingsSchema = z
  .object({ name: z.string().trim().min(1, "Name the budget.").max(200), max_budget: amount, soft_budget: amount })
  .refine((v) => v.max_budget === "" || v.soft_budget === "" || Number(v.soft_budget) <= Number(v.max_budget), {
    path: ["soft_budget"],
    message: "At most the limit.",
  });

/** The amount as typed when it is the same number, so an unchanged field is not sent. */
const same = (typed: string, stored?: string | null) => (typed === "" ? !stored : !!stored && Number(typed) === Number(stored));

function Settings({ budget, onSaved }: { budget: Budget; onSaved: (b: Budget) => void }) {
  const { can } = useSession();
  const form = useForm<z.infer<typeof settingsSchema>>({
    resolver: zodResolver(settingsSchema),
    defaultValues: { name: budget.name, max_budget: budget.max_budget ? String(Number(budget.max_budget)) : "", soft_budget: budget.soft_budget ? String(Number(budget.soft_budget)) : "" },
  });
  const { errors, isSubmitting, isDirty } = form.formState;
  const write = can("budgets:write");
  return (
    <Card>
      <CardHeader>
        <CardTitle>Settings</CardTitle>
        <CardDescription>
          {describeWindow(budget.duration, budget.timezone)}
          {budget.per_session ? ", for each session on its own" : ""}. The window cannot change: create another budget for a different one.
        </CardDescription>
      </CardHeader>
      <CardContent>
        <form
          className="grid gap-4"
          noValidate
          onSubmit={form.handleSubmit(async (v) => {
            try {
              const saved = await data(
                api.PATCH("/admin/v1/budgets/{id}", {
                  params: { path: { id: budget.id } },
                  body: {
                    ...(v.name !== budget.name ? { name: v.name } : {}),
                    ...(same(v.max_budget, budget.max_budget) ? {} : { max_budget: v.max_budget || null }),
                    ...(same(v.soft_budget, budget.soft_budget) ? {} : { soft_budget: v.soft_budget || null }),
                  },
                }),
              );
              toast.success("Saved");
              onSaved(saved);
            } catch (e) {
              toast.error(e instanceof Error ? e.message : "Could not save.");
            }
          })}
        >
          <Field id="bs-name" label="Name" error={errors.name?.message}>
            <Input disabled={!write} {...described("bs-name", errors.name?.message)} {...form.register("name")} />
          </Field>
          <div className="grid gap-4 sm:grid-cols-2">
            <Field id="bs-max" label="Limit (USD)" hint="Empty: never refused." error={errors.max_budget?.message}>
              <Input disabled={!write} inputMode="decimal" {...described("bs-max", errors.max_budget?.message, true)} {...form.register("max_budget")} />
            </Field>
            <Field id="bs-soft" label="Alert at (USD)" hint="Empty: no alert line." error={errors.soft_budget?.message}>
              <Input disabled={!write} inputMode="decimal" {...described("bs-soft", errors.soft_budget?.message, true)} {...form.register("soft_budget")} />
            </Field>
          </div>
          {write && (
            <div className="flex justify-end">
              <Button type="submit" disabled={isSubmitting || !isDirty}>
                {isSubmitting && <LoaderCircleIcon className="animate-spin" />} Save
              </Button>
            </div>
          )}
        </form>
      </CardContent>
    </Card>
  );
}

const increaseSchema = z.object({
  amount: z.string().trim().refine(isMoney, { message: "Dollars, such as 50." }),
  days: z.string().trim().refine((v) => /^\d+$/.test(v) && Number(v) >= 1 && Number(v) <= 365, { message: "Whole days, from 1 to 365." }),
});

function TemporaryIncrease({ budget, onSaved }: { budget: Budget; onSaved: (b: Budget) => void }) {
  const { can } = useSession();
  const { confirm, dialog } = useConfirm();
  const form = useForm<z.infer<typeof increaseSchema>>({ resolver: zodResolver(increaseSchema), defaultValues: { amount: "", days: "7" } });
  const { errors, isSubmitting } = form.formState;
  const active = budget.temp_increase && budget.temp_increase_expires_at && new Date(budget.temp_increase_expires_at) > new Date();
  if (!budget.max_budget) return null;
  return (
    <Card>
      <CardHeader>
        <CardTitle>Temporary increase</CardTitle>
        <CardDescription>Added to the limit for a while, then gone by itself.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4">
        {active ? (
          <div className="flex flex-wrap items-center justify-between gap-2 text-sm">
            <span>
              <strong>+{money(budget.temp_increase)}</strong> until {dateTime(budget.temp_increase_expires_at)} ({relative(budget.temp_increase_expires_at)})
            </span>
            {can("budgets:write") && (
              <Button
                variant="outline"
                size="sm"
                onClick={() =>
                  confirm({
                    title: "End the increase now?",
                    body: "The limit goes back to what it was, from the next request.",
                    confirm: "End it",
                    done: "Ended",
                    action: async () => onSaved(await data(api.PATCH("/admin/v1/budgets/{id}", { params: { path: { id: budget.id } }, body: { temp_increase: null } }))),
                  })
                }
              >
                End it now
              </Button>
            )}
          </div>
        ) : (
          <p className="text-sm text-muted-foreground">None now.</p>
        )}
        {can("budgets:write") && (
          <form
            className="flex flex-wrap items-end gap-2"
            noValidate
            onSubmit={form.handleSubmit(async (v) => {
              try {
                const saved = await data(
                  api.PATCH("/admin/v1/budgets/{id}", { params: { path: { id: budget.id } }, body: { temp_increase: v.amount, temp_increase_expires_in: `${v.days}d` } }),
                );
                toast.success(`+${money(v.amount)} for ${v.days} days`);
                form.reset({ amount: "", days: "7" });
                onSaved(saved);
              } catch (e) {
                toast.error(e instanceof Error ? e.message : "Could not raise it.");
              }
            })}
          >
            <Field id="ti-amount" label="Add (USD)" error={errors.amount?.message}>
              <Input className="w-32" inputMode="decimal" {...described("ti-amount", errors.amount?.message)} {...form.register("amount")} />
            </Field>
            <Field id="ti-days" label="For (days)" error={errors.days?.message}>
              <Input className="w-24" inputMode="numeric" {...described("ti-days", errors.days?.message)} {...form.register("days")} />
            </Field>
            <Button type="submit" variant="outline" disabled={isSubmitting}>
              {isSubmitting && <LoaderCircleIcon className="animate-spin" />} {active ? "Replace it" : "Raise the limit"}
            </Button>
          </form>
        )}
      </CardContent>
      {dialog}
    </Card>
  );
}

function Assign({ budget, onDone }: { budget: Budget; onDone: () => void }) {
  const [entity, setEntity] = useState<Entity | null>(null);
  const [model, setModel] = useState("");
  const [fallback, setFallback] = useState("");
  const [busy, setBusy] = useState(false);
  async function submit() {
    if (!entity) return;
    setBusy(true);
    try {
      await data(
        api.POST("/admin/v1/budgets/{id}/assignments", {
          params: { path: { id: budget.id } },
          body: { ...entity, model: model.trim() || null, fallback_model: fallback.trim() || null },
        }),
      );
      toast.success("Applied");
      onDone();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not apply it.");
    } finally {
      setBusy(false);
    }
  }
  return (
    <div className="grid gap-4">
      <EntityPicker value={entity} onChange={setEntity} types={BUDGET_TYPES} />
      <Field id="a-model" label="Only for the model" hint="Optional: a model name, or a pattern ending in `*`. Empty: every model.">
        <Input id="a-model" aria-describedby="a-model-hint" value={model} onChange={(e) => setModel(e.target.value)} />
      </Field>
      {!budget.per_session && (
        <Field id="a-fallback" label="Once used up, send requests to" hint="Optional: a cheaper model, instead of refusing them.">
          <Input id="a-fallback" aria-describedby="a-fallback-hint" value={fallback} onChange={(e) => setFallback(e.target.value)} />
        </Field>
      )}
      <div className="flex justify-end">
        <Button onClick={submit} disabled={!entity || busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />} Apply the budget
        </Button>
      </div>
    </div>
  );
}

function AssignmentRow({ a, budget, onChanged }: { a: Assignment; budget: Budget; onChanged: () => void }) {
  const { can } = useSession();
  const { confirm, dialog } = useConfirm();
  const name = useNames(a.entity_type, [a.entity_id]);
  const id = a.entity_type === "customer" ? a.entity_id.split(":").slice(1).join(":") : a.entity_id;
  const href = entityHref(a.entity_type, a.entity_id);
  const limit = effectiveLimit(budget);
  const spent = Number(a.spend);
  return (
    <TableRow data-testid={`assignment-${a.entity_type}-${id}`}>
      <TableCell>
        <div className="text-xs text-muted-foreground">{ENTITY_LABEL[a.entity_type] ?? a.entity_type}</div>
        {href ? (
          <Link href={href} className="font-medium underline-offset-4 hover:underline">
            {name(a.entity_id)}
          </Link>
        ) : (
          <span className="font-medium">{a.entity_type === "customer" ? id : name(a.entity_id)}</span>
        )}
      </TableCell>
      <TableCell className="text-muted-foreground">
        {a.model || "Every model"}
        {a.fallback_model && <div className="text-xs">then {a.fallback_model}</div>}
      </TableCell>
      <TableCell>
        <Meter label={`Spend of ${name(a.entity_id)}`} used={spent} limit={limit} text={limit ? `${money(spent)} of ${money(limit)}` : `${money(spent)} spent`} />
      </TableCell>
      <TableCell className="text-muted-foreground">{a.reset_at ? `Starts again ${relative(a.reset_at)}` : "Never starts again"}</TableCell>
      <TableCell className="text-right whitespace-nowrap">
        {can("budgets:write") && (
          <>
            <Button
              variant="ghost"
              size="icon"
              aria-label={`Start ${name(a.entity_id)}'s window again`}
              onClick={() =>
                confirm({
                  title: "Start its window again now?",
                  body: "Its spend in this budget goes back to nothing. What was spent stays in the usage records.",
                  confirm: "Start again",
                  done: "Started again",
                  action: async () => {
                    await data(api.POST("/admin/v1/budget_assignments/{id}/reset", { params: { path: { id: a.id } } }));
                    onChanged();
                  },
                })
              }
            >
              <RotateCcwIcon />
            </Button>
            <Button
              variant="ghost"
              size="icon"
              aria-label={`Stop limiting ${name(a.entity_id)}`}
              onClick={() =>
                confirm({
                  title: `Stop limiting ${name(a.entity_id)} with this budget?`,
                  body: "Its spend is no longer limited by it, from the next request.",
                  confirm: "Stop",
                  destructive: true,
                  done: "Stopped",
                  action: async () => {
                    await data(api.DELETE("/admin/v1/budget_assignments/{id}", { params: { path: { id: a.id } } }));
                    onChanged();
                  },
                })
              }
            >
              <Trash2Icon />
            </Button>
          </>
        )}
        {dialog}
      </TableCell>
    </TableRow>
  );
}

function Assignments({ budget }: { budget: Budget }) {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const [adding, setAdding] = useState(false);
  const assignments = useQuery({
    queryKey: ["budget", budget.id, "assignments"],
    queryFn: () => data(api.GET("/admin/v1/budgets/{id}/assignments", { params: { path: { id: budget.id } } })),
    refetchInterval: 15_000,
  });
  const refresh = () => {
    queryClient.invalidateQueries({ queryKey: ["budget", budget.id, "assignments"] });
    queryClient.invalidateQueries({ queryKey: ["budget-assignments"] });
  };
  return (
    <Card>
      <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-2">
        <div className="space-y-1">
          <CardTitle>Applies to</CardTitle>
          <CardDescription>Each is counted on its own, against the whole limit.</CardDescription>
        </div>
        {can("budgets:write") && (
          <Button size="sm" variant="outline" onClick={() => setAdding(true)}>
            <PlusIcon /> Apply it
          </Button>
        )}
      </CardHeader>
      <CardContent>
        {assignments.error ? (
          <ErrorState error={assignments.error} retry={() => assignments.refetch()} />
        ) : assignments.isPending ? (
          <Skeleton className="h-24" />
        ) : assignments.data.data.length === 0 ? (
          <p className="text-sm text-muted-foreground">Nothing yet: it limits nothing until applied.</p>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>What</TableHead>
                <TableHead>Model</TableHead>
                <TableHead>Spent in this window</TableHead>
                <TableHead>Window</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {assignments.data.data.map((a) => (
                <AssignmentRow key={a.id} a={a} budget={budget} onChanged={refresh} />
              ))}
            </TableBody>
          </Table>
        )}
      </CardContent>
      <Dialog open={adding} onOpenChange={setAdding}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Apply {budget.name}</DialogTitle>
            <DialogDescription>Applying a budget takes authority over what it limits.</DialogDescription>
          </DialogHeader>
          <Assign
            budget={budget}
            onDone={() => {
              setAdding(false);
              refresh();
            }}
          />
        </DialogContent>
      </Dialog>
    </Card>
  );
}

export default function BudgetPage() {
  const { id } = useParams<{ id: string }>();
  const router = useRouter();
  const queryClient = useQueryClient();
  const { can } = useSession();
  const { confirm, dialog } = useConfirm();
  const budget = useQuery({ queryKey: ["budget", id], queryFn: () => data(api.GET("/admin/v1/budgets/{id}", { params: { path: { id } } })) });

  if (budget.error)
    return (
      <>
        <Back />
        <ErrorState error={budget.error} retry={() => budget.refetch()} />
      </>
    );
  if (budget.isPending) return <Skeleton className="h-96" />;
  const b = budget.data;
  const setBudget = (saved: Budget) => {
    queryClient.setQueryData(["budget", id], saved);
    queryClient.invalidateQueries({ queryKey: ["budgets"] });
  };

  return (
    <>
      <Back />
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="space-y-1">
          <h1 className="flex items-center gap-3 text-2xl font-semibold tracking-tight">
            {b.name} {b.per_session && <Badge variant="outline">Per session</Badge>}
          </h1>
          <p className="text-sm text-muted-foreground">
            {b.max_budget ? `${money(b.max_budget)} limit` : "No limit"}
            {b.soft_budget ? ` · alert at ${money(b.soft_budget)}` : ""}
          </p>
        </div>
        {can("budgets:write") && (
          <Button
            variant="destructive"
            onClick={() =>
              confirm({
                title: `Delete ${b.name}?`,
                body: "Only a budget applied to nothing can be deleted.",
                confirm: "Delete",
                destructive: true,
                done: "Deleted",
                action: async () => {
                  await data(api.DELETE("/admin/v1/budgets/{id}", { params: { path: { id } } }));
                  queryClient.invalidateQueries({ queryKey: ["budgets"] });
                  router.push("/budgets");
                },
              })
            }
          >
            <Trash2Icon /> Delete
          </Button>
        )}
      </div>
      <Settings key={b.updated_at} budget={b} onSaved={setBudget} />
      <TemporaryIncrease budget={b} onSaved={setBudget} />
      <Assignments budget={b} />
      {dialog}
    </>
  );
}

function Back() {
  return (
    <Link href="/budgets" className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
      <ArrowLeftIcon className="size-4" /> Budgets
    </Link>
  );
}
