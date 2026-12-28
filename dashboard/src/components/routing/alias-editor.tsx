"use client";

import { PlusIcon, Trash2Icon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import type { AliasRow } from "@/lib/routing";

/** Other names for model groups, each standing for one group. */
export function AliasEditor({ rows, onChange, groups, error }: { rows: AliasRow[]; onChange: (rows: AliasRow[]) => void; groups: string[]; error?: string }) {
  const edit = (i: number, patch: Partial<AliasRow>) => onChange(rows.map((r, j) => (j === i ? { ...r, ...patch } : r)));
  return (
    <div className="grid gap-2" id="r-aliases">
      {rows.length === 0 && <p className="text-sm text-muted-foreground">None.</p>}
      {rows.map((row, i) => (
        <div key={i} className="grid items-center gap-2 sm:grid-cols-[14rem_auto_14rem_auto_auto]" data-testid={`alias-${i}`}>
          <Input value={row.name} onChange={(e) => edit(i, { name: e.target.value })} placeholder="Another name" aria-label={`Alias ${i + 1}: name`} />
          <span className="text-sm text-muted-foreground">stands for</span>
          <Select value={row.to || undefined} onValueChange={(to) => edit(i, { to })}>
            <SelectTrigger aria-label={`Alias ${i + 1}: group`}>
              <SelectValue placeholder="Choose a group" />
            </SelectTrigger>
            <SelectContent>
              {groups.map((g) => (
                <SelectItem key={g} value={g}>
                  {g}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          <label className="flex items-center gap-2 text-sm">
            <Checkbox checked={row.hidden} onCheckedChange={(v) => edit(i, { hidden: v === true })} aria-label={`Alias ${i + 1}: left out of the model list`} />
            Left out of the model list
          </label>
          <Button type="button" variant="ghost" size="icon" aria-label={`Remove the alias ${row.name || i + 1}`} onClick={() => onChange(rows.filter((_, j) => j !== i))}>
            <Trash2Icon />
          </Button>
        </div>
      ))}
      {error && (
        <p role="alert" className="text-xs text-destructive">
          {error}
        </p>
      )}
      <Button type="button" variant="outline" size="sm" className="w-fit" onClick={() => onChange([...rows, { name: "", to: "", hidden: false }])} disabled={groups.length === 0}>
        <PlusIcon /> Add an alias
      </Button>
    </div>
  );
}
