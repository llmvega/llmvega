"use client";

import { SearchIcon } from "lucide-react";
import { useMemo, useState } from "react";
import { Badge } from "@/components/ui/badge";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { capabilitiesOf, capabilityLabel, filterHub, formatPerMillion, formatTokens, orderedCapabilities, sortHub, type HubModel, type HubSort } from "@/lib/hub";

const MODE_LABEL: Record<string, string> = { chat: "Chat", embedding: "Embeddings", rerank: "Reranking" };
const ALL = "all";

/**
 * The catalogue with a search, filters and a sort. `detailed` adds how many deployments serve each
 * model and its tags, which only the signed-in see.
 */
export function HubTable({ models, detailed }: { models: HubModel[]; detailed?: boolean }) {
  const [text, setText] = useState("");
  const [mode, setMode] = useState(ALL);
  const [capability, setCapability] = useState(ALL);
  const [sort, setSort] = useState<HubSort>("name");
  const modes = useMemo(() => [...new Set(models.map((m) => m.mode))].sort(), [models]);
  const capabilities = useMemo(() => capabilitiesOf(models), [models]);
  const shown = sortHub(filterHub(models, { text, mode: mode === ALL ? undefined : mode, capability: capability === ALL ? undefined : capability }), sort);

  return (
    <div className="grid gap-4">
      <div className="flex flex-wrap items-end gap-3">
        <div className="grid gap-1.5">
          <Label htmlFor="hub-search">Search</Label>
          <div className="relative">
            <SearchIcon className="pointer-events-none absolute top-2.5 left-2.5 size-4 text-muted-foreground" aria-hidden />
            <Input id="hub-search" className="w-64 pl-8" value={text} placeholder="Name, description, provider or tag" onChange={(e) => setText(e.target.value)} />
          </div>
        </div>
        <div className="grid gap-1.5">
          <Label htmlFor="hub-mode">Kind</Label>
          <Select value={mode} onValueChange={setMode}>
            <SelectTrigger id="hub-mode" className="w-40">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value={ALL}>Any kind</SelectItem>
              {modes.map((m) => (
                <SelectItem key={m} value={m}>
                  {MODE_LABEL[m] ?? m}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
        <div className="grid gap-1.5">
          <Label htmlFor="hub-capability">Can do</Label>
          <Select value={capability} onValueChange={setCapability}>
            <SelectTrigger id="hub-capability" className="w-48">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value={ALL}>Anything</SelectItem>
              {capabilities.map((c) => (
                <SelectItem key={c} value={c}>
                  {capabilityLabel(c)}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
        <div className="grid gap-1.5">
          <Label htmlFor="hub-sort">Order</Label>
          <Select value={sort} onValueChange={(v) => setSort(v as HubSort)}>
            <SelectTrigger id="hub-sort" className="w-48">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value="name">By name</SelectItem>
              <SelectItem value="input">Cheapest first</SelectItem>
              <SelectItem value="context">Longest context first</SelectItem>
            </SelectContent>
          </Select>
        </div>
        <p className="ml-auto text-sm text-muted-foreground" aria-live="polite">
          {shown.length === models.length ? `${models.length} models` : `${shown.length} of ${models.length} models`}
        </p>
      </div>
      {shown.length === 0 ? (
        <p className="rounded-lg border border-dashed px-6 py-10 text-center text-sm text-muted-foreground">No model matches.</p>
      ) : (
        <div className="overflow-x-auto rounded-lg border">
          <Table aria-label="Models">
            <TableHeader>
              <TableRow>
                <TableHead>Model</TableHead>
                <TableHead>Kind</TableHead>
                <TableHead className="text-right">Context</TableHead>
                <TableHead className="text-right">Input / 1M tokens</TableHead>
                <TableHead className="text-right">Output / 1M tokens</TableHead>
                <TableHead>Can do</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {shown.map((m) => (
                <TableRow key={m.name} data-testid={`hub-${m.name}`}>
                  <TableCell>
                    <div className="font-mono font-medium">{m.name}</div>
                    {m.description && <div className="max-w-md text-sm">{m.description}</div>}
                    <div className="text-xs text-muted-foreground">
                      {m.providers.join(", ")}
                      {detailed && ` · ${m.deployments} ${m.deployments === 1 ? "deployment" : "deployments"}`}
                    </div>
                    {detailed && m.tags.length > 0 && (
                      <div className="mt-1 flex flex-wrap gap-1">
                        {m.tags.map((t) => (
                          <Badge key={t} variant="outline" className="font-normal">
                            {t}
                          </Badge>
                        ))}
                      </div>
                    )}
                  </TableCell>
                  <TableCell>{MODE_LABEL[m.mode] ?? m.mode}</TableCell>
                  <TableCell className="text-right tabular-nums" title={m.max_output_tokens ? `Up to ${formatTokens(m.max_output_tokens)} out` : undefined}>
                    {formatTokens(m.max_input_tokens)}
                  </TableCell>
                  <TableCell className="text-right tabular-nums">{formatPerMillion(m.input_per_million)}</TableCell>
                  <TableCell className="text-right tabular-nums">{formatPerMillion(m.output_per_million)}</TableCell>
                  <TableCell>
                    <div className="flex max-w-80 flex-wrap gap-1">
                      {orderedCapabilities(m.supports).map((c) => (
                        <Badge key={c} variant="secondary" className="font-normal">
                          {capabilityLabel(c)}
                        </Badge>
                      ))}
                      {m.supports.length === 0 && <span className="text-xs text-muted-foreground">Not listed</span>}
                    </div>
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}
      <p className="text-xs text-muted-foreground">
        Prices are in US dollars, as this gateway charges them, for the cheapest of a model&apos;s deployments. A dash means no price is known.
      </p>
    </div>
  );
}
