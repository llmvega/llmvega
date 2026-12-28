"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PlusIcon, Trash2Icon } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { Field } from "@/components/forms/field";
import { ErrorState } from "@/components/states";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { dateTime } from "@/lib/format";
import { fractionToPercent, percentToFraction, providerLabel } from "@/lib/pricing";

interface Row {
  provider: string;
  discount: string | null;
  margin: string | null;
  /** Set while running, rather than in the configuration file. */
  here: boolean;
  updated_at?: string;
}

function AdjustmentForm({ initial, onDone }: { initial?: Row; onDone: () => void }) {
  const providers = useQuery({ queryKey: ["providers"], queryFn: () => data(api.GET("/admin/v1/providers")) });
  const [provider, setProvider] = useState(initial?.provider ?? "");
  const [discount, setDiscount] = useState(initial?.discount ? fractionToPercent(initial.discount).replace("%", "") : "");
  const [margin, setMargin] = useState(initial?.margin ? fractionToPercent(initial.margin).replace("%", "") : "");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const options = ["*", ...(providers.data?.data ?? []).map((p) => p.id).sort((a, b) => a.localeCompare(b))];

  async function submit(e: React.FormEvent) {
    e.preventDefault();
    const d = discount.trim() ? percentToFraction(discount) : null;
    const m = margin.trim() ? percentToFraction(margin) : null;
    if (!provider) return setError("Choose a provider.");
    if ((discount.trim() && d === null) || (margin.trim() && m === null)) return setError("Percentages are plain numbers, such as 10 or 7.5.");
    if (d !== null && Number(d) > 1) return setError("A discount is at most 100%.");
    if (m !== null && Number(m) > 100) return setError("A margin is at most 10,000%.");
    if (d === null && m === null) return setError("Give a discount, a margin, or both.");
    setError(null);
    setBusy(true);
    try {
      await data(api.PUT("/admin/v1/pricing/adjustments", { body: { provider, discount: d, margin: m } }));
      toast.success("Saved");
      onDone();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : "Could not save it.");
    } finally {
      setBusy(false);
    }
  }

  return (
    <form className="grid gap-4" noValidate onSubmit={submit}>
      <Field id="adj-provider" label="Provider">
        <Select value={provider} onValueChange={setProvider} disabled={!!initial}>
          <SelectTrigger id="adj-provider">
            <SelectValue placeholder="Choose one" />
          </SelectTrigger>
          <SelectContent>
            {options.map((p) => (
              <SelectItem key={p} value={p}>
                {providerLabel(p)}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </Field>
      <div className="grid gap-4 sm:grid-cols-2">
        <Field id="adj-discount" label="Discount (%)" hint="Taken off what its requests cost. Empty: none here.">
          <Input id="adj-discount" aria-describedby="adj-discount-hint" inputMode="decimal" placeholder="10" value={discount} onChange={(e) => setDiscount(e.target.value)} />
        </Field>
        <Field id="adj-margin" label="Margin (%)" hint="Added after any discount. Empty: none here.">
          <Input id="adj-margin" aria-describedby="adj-margin-hint" inputMode="decimal" placeholder="20" value={margin} onChange={(e) => setMargin(e.target.value)} />
        </Field>
      </div>
      {error && (
        <p role="alert" className="text-sm text-destructive">
          {error}
        </p>
      )}
      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />} Save
        </Button>
      </div>
    </form>
  );
}

/**
 * Discounts and margins on what requests cost, by provider: those the configuration file sets, and
 * those set here, which take the file's place for the same provider from the next request.
 */
export function AdjustmentsCard() {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [editing, setEditing] = useState<Row | "new" | null>(null);
  const query = useQuery({ queryKey: ["pricing", "adjustments"], queryFn: () => data(api.GET("/admin/v1/pricing/adjustments")) });
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["pricing"] });
  const write = can("models:write");

  const rows: Row[] = [];
  if (query.data) {
    const here = new Map(query.data.data.map((a) => [a.provider, a]));
    for (const a of query.data.data) rows.push({ provider: a.provider, discount: a.discount ?? null, margin: a.margin ?? null, here: true, updated_at: a.updated_at });
    const filed = new Set([...Object.keys(query.data.configured_discounts), ...Object.keys(query.data.configured_margins)]);
    for (const p of filed) {
      if (here.has(p)) continue;
      rows.push({ provider: p, discount: query.data.configured_discounts[p] ?? null, margin: query.data.configured_margins[p] ?? null, here: false });
    }
    rows.sort((a, b) => (a.provider === "*" ? 1 : b.provider === "*" ? -1 : a.provider.localeCompare(b.provider)));
  }

  return (
    <Card>
      <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-2">
        <div className="space-y-1">
          <CardTitle>Discounts and margins</CardTitle>
          <CardDescription>
            Taken off or added to what each provider&apos;s requests cost, the discount first. One set here takes the place of the configuration file&apos;s for the same provider; a provider without its own takes the one for every other provider.
          </CardDescription>
        </div>
        {write && (
          <Button variant="outline" size="sm" onClick={() => setEditing("new")}>
            <PlusIcon /> Set a discount or margin
          </Button>
        )}
      </CardHeader>
      <CardContent>
        {query.error ? (
          <ErrorState error={query.error} retry={() => query.refetch()} />
        ) : query.isPending ? (
          <Skeleton className="h-20" />
        ) : rows.length === 0 ? (
          <p className="text-sm text-muted-foreground">None: requests cost what their prices say.</p>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Provider</TableHead>
                <TableHead className="text-right">Discount</TableHead>
                <TableHead className="text-right">Margin</TableHead>
                <TableHead>From</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((r) => (
                <TableRow key={r.provider} data-testid={`adjustment-${r.provider}`}>
                  <TableCell className="font-medium">{providerLabel(r.provider)}</TableCell>
                  <TableCell className="text-right tabular-nums">{fractionToPercent(r.discount)}</TableCell>
                  <TableCell className="text-right tabular-nums">{fractionToPercent(r.margin)}</TableCell>
                  <TableCell className="text-muted-foreground">{r.here ? `Set here ${r.updated_at ? dateTime(r.updated_at) : ""}` : "The configuration file"}</TableCell>
                  <TableCell className="text-right whitespace-nowrap">
                    {write && (
                      <Button variant="ghost" size="sm" onClick={() => setEditing(r)}>
                        {r.here ? "Change" : "Set here instead"}
                      </Button>
                    )}
                    {write && r.here && (
                      <Button
                        variant="ghost"
                        size="icon"
                        aria-label={`Remove what was set here for ${providerLabel(r.provider)}`}
                        onClick={() =>
                          confirm({
                            title: `Remove what was set for ${providerLabel(r.provider)}?`,
                            body: "The configuration file's discount and margin apply again, from the next request.",
                            confirm: "Remove",
                            destructive: true,
                            done: "Removed",
                            action: async () => {
                              await data(api.DELETE("/admin/v1/pricing/adjustments", { params: { query: { provider: r.provider } } }));
                              await refresh();
                            },
                          })
                        }
                      >
                        <Trash2Icon />
                      </Button>
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}
      </CardContent>
      <Dialog open={editing !== null} onOpenChange={(open) => !open && setEditing(null)}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>{editing && editing !== "new" ? `Discount and margin for ${providerLabel(editing.provider)}` : "Set a discount or margin"}</DialogTitle>
            <DialogDescription>Applies from the next request, on every instance.</DialogDescription>
          </DialogHeader>
          {editing !== null && (
            <AdjustmentForm
              initial={editing === "new" ? undefined : editing}
              onDone={() => {
                setEditing(null);
                void refresh();
              }}
            />
          )}
        </DialogContent>
      </Dialog>
      {dialog}
    </Card>
  );
}
