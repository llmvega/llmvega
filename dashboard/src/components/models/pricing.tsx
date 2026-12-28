"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PlusIcon, Trash2Icon, TriangleAlertIcon } from "lucide-react";
import { useState } from "react";
import { useForm } from "react-hook-form";
import { toast } from "sonner";
import { z } from "zod";
import { useConfirm } from "@/components/confirm";
import { described, Field } from "@/components/forms/field";
import { ErrorState } from "@/components/states";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { count, dateTime } from "@/lib/format";

/** A price per token as the API takes it: a plain decimal string. */
const price = z
  .string()
  .trim()
  .refine((v) => v === "" || /^\d+(\.\d+)?$/.test(v), { message: "A decimal number, such as 0.0000025." });

const schema = z
  .object({
    provider: z.string().trim().min(1, "Which provider."),
    model: z.string().trim().min(1, "The provider's name for the model."),
    input: price,
    output: price,
  })
  .refine((v) => v.input || v.output, { path: ["input"], message: "Give at least one price." });
type Values = z.infer<typeof schema>;

/** Per million tokens, which is how providers publish prices, from per token. */
function perMillion(perToken: unknown) {
  const n = Number(perToken);
  return Number.isFinite(n) ? `$${(n * 1_000_000).toFixed(n * 1e6 < 1 ? 4 : 2)}` : "—";
}

function OverrideForm({ onDone }: { onDone: () => void }) {
  const form = useForm<Values>({ resolver: zodResolver(schema), defaultValues: { provider: "", model: "", input: "", output: "" } });
  const { errors, isSubmitting } = form.formState;
  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={form.handleSubmit(async (v) => {
        const prices: Record<string, string> = {};
        if (v.input) prices.input_cost_per_token = v.input;
        if (v.output) prices.output_cost_per_token = v.output;
        try {
          await data(api.PUT("/admin/v1/pricing/overrides", { body: { provider: v.provider, model: v.model, prices } }));
          toast.success("Price saved");
          onDone();
        } catch (e) {
          toast.error(e instanceof Error ? e.message : "Could not save the price.");
        }
      })}
    >
      <div className="grid gap-4 sm:grid-cols-2">
        <Field id="p-provider" label="Provider" error={errors.provider?.message}>
          <Input placeholder="openai" {...described("p-provider", errors.provider?.message)} {...form.register("provider")} />
        </Field>
        <Field id="p-model" label="Model" error={errors.model?.message}>
          <Input placeholder="gpt-4o" {...described("p-model", errors.model?.message)} {...form.register("model")} />
        </Field>
        <Field id="p-input" label="Input, per token (USD)" hint="Empty keeps the catalog's." error={errors.input?.message}>
          <Input inputMode="decimal" placeholder="0.0000025" {...described("p-input", errors.input?.message, true)} {...form.register("input")} />
        </Field>
        <Field id="p-output" label="Output, per token (USD)" hint="Empty keeps the catalog's." error={errors.output?.message}>
          <Input inputMode="decimal" placeholder="0.00001" {...described("p-output", errors.output?.message, true)} {...form.register("output")} />
        </Field>
      </div>
      <div className="flex justify-end">
        <Button type="submit" disabled={isSubmitting}>
          {isSubmitting && <LoaderCircleIcon className="animate-spin" />} Save the price
        </Button>
      </div>
    </form>
  );
}

/** The price catalog this release carries, deployments it cannot price, and prices set here. */
export function PricingCard() {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [adding, setAdding] = useState(false);
  const summary = useQuery({ queryKey: ["pricing"], queryFn: () => data(api.GET("/admin/v1/pricing")) });
  const overrides = useQuery({ queryKey: ["pricing", "overrides"], queryFn: () => data(api.GET("/admin/v1/pricing/overrides")) });
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["pricing"] });

  return (
    <Card>
      <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-2">
        <div className="space-y-1">
          <CardTitle>Prices</CardTitle>
          <CardDescription>
            {summary.data
              ? `The catalog in this release prices ${count(summary.data.catalog_entries)} models (taken ${summary.data.catalog_retrieved}, revision ${summary.data.catalog_commit.slice(0, 12)}). It changes only with a release; set prices here between them.`
              : "The price catalog and prices set here"}
          </CardDescription>
        </div>
        {can("models:write") && (
          <Button variant="outline" size="sm" onClick={() => setAdding(true)}>
            <PlusIcon /> Set a price
          </Button>
        )}
      </CardHeader>
      <CardContent className="grid gap-4">
        {summary.error && <ErrorState error={summary.error} retry={() => summary.refetch()} />}
        {summary.data && summary.data.unpriced_deployments.length > 0 && (
          <Alert variant="warning">
            <TriangleAlertIcon />
            <AlertDescription>
              No price is known for {summary.data.unpriced_deployments.join(", ")}: {summary.data.blocks_unpriced ? "their requests are refused." : "their requests cost nothing here."}
            </AlertDescription>
          </Alert>
        )}
        {overrides.error ? (
          <ErrorState error={overrides.error} retry={() => overrides.refetch()} />
        ) : overrides.isPending ? (
          <Skeleton className="h-24" />
        ) : overrides.data.data.length === 0 ? (
          <p className="text-sm text-muted-foreground">No prices are set here: the catalog&apos;s apply.</p>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Provider and model</TableHead>
                <TableHead className="text-right">Input / 1M</TableHead>
                <TableHead className="text-right">Output / 1M</TableHead>
                <TableHead>Set</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {overrides.data.data.map((o) => {
                const prices = (o.prices ?? {}) as Record<string, unknown>;
                return (
                  <TableRow key={`${o.provider}/${o.model}`}>
                    <TableCell>
                      <span className="text-muted-foreground">{o.provider}</span> · <span className="font-mono text-xs">{o.model}</span>
                    </TableCell>
                    <TableCell className="text-right tabular-nums">{"input_cost_per_token" in prices ? perMillion(prices.input_cost_per_token) : "catalog"}</TableCell>
                    <TableCell className="text-right tabular-nums">{"output_cost_per_token" in prices ? perMillion(prices.output_cost_per_token) : "catalog"}</TableCell>
                    <TableCell className="text-muted-foreground">{dateTime(o.updated_at)}</TableCell>
                    <TableCell className="text-right">
                      {can("models:write") && (
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Remove the price for ${o.provider} ${o.model}`}
                          onClick={() =>
                            confirm({
                              title: `Remove the price for ${o.model}?`,
                              body: "The catalog's price applies again, from the next request.",
                              confirm: "Remove",
                              destructive: true,
                              done: "Removed",
                              action: async () => {
                                await data(api.DELETE("/admin/v1/pricing/overrides", { params: { query: { provider: o.provider, model: o.model } } }));
                                refresh();
                              },
                            })
                          }
                        >
                          <Trash2Icon />
                        </Button>
                      )}
                    </TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        )}
      </CardContent>
      <Dialog open={adding} onOpenChange={setAdding}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Set a price</DialogTitle>
            <DialogDescription>Replaces any price set here for that model; the catalog keeps the rest.</DialogDescription>
          </DialogHeader>
          <OverrideForm
            onDone={() => {
              setAdding(false);
              refresh();
            }}
          />
        </DialogContent>
      </Dialog>
      {dialog}
    </Card>
  );
}
