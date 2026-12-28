"use client";

import { PlusIcon, Trash2Icon } from "lucide-react";
import { ListInput } from "@/components/forms/list-input";
import { Button } from "@/components/ui/button";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";

/** Lists of groups each group falls back to, in order. */
export function FallbackEditor({
  id,
  rows,
  onChange,
  groups,
  error,
  name,
}: {
  id: string;
  /** What these lists are for, naming each control apart from other editors' on the page. */
  name: string;
  rows: { group: string; to: string[] }[];
  onChange: (rows: { group: string; to: string[] }[]) => void;
  groups: string[];
  error?: string;
}) {
  const used = new Set(rows.map((r) => r.group));
  return (
    <div className="grid gap-2" id={id}>
      {rows.length === 0 && <p className="text-sm text-muted-foreground">None.</p>}
      {rows.map((row, i) => (
        <div key={i} className="grid items-start gap-2 sm:grid-cols-[14rem_auto_1fr_auto]">
          <Select value={row.group || undefined} onValueChange={(g) => onChange(rows.map((r, j) => (j === i ? { ...r, group: g } : r)))}>
            <SelectTrigger aria-label={`${name}: group ${i + 1}`}>
              <SelectValue placeholder="Choose a group" />
            </SelectTrigger>
            <SelectContent>
              {groups
                .filter((g) => g === row.group || !used.has(g))
                .map((g) => (
                  <SelectItem key={g} value={g}>
                    {g}
                  </SelectItem>
                ))}
            </SelectContent>
          </Select>
          <span className="pt-2 text-sm text-muted-foreground">falls back to</span>
          <ListInput
            id={`${id}-${i}`}
            value={row.to}
            onChange={(to) => onChange(rows.map((r, j) => (j === i ? { ...r, to } : r)))}
            suggestions={groups.filter((g) => g !== row.group)}
            validate={(g) => (!groups.includes(g) ? `There is no group ${g}.` : g === row.group ? "Not to itself." : undefined)}
            placeholder="Groups, in order"
          />
          <Button type="button" variant="ghost" size="icon" aria-label={`${name}: remove the list for ${row.group || `group ${i + 1}`}`} onClick={() => onChange(rows.filter((_, j) => j !== i))}>
            <Trash2Icon />
          </Button>
        </div>
      ))}
      {error && (
        <p role="alert" className="text-xs text-destructive">
          {error}
        </p>
      )}
      <Button type="button" variant="outline" size="sm" className="w-fit" onClick={() => onChange([...rows, { group: "", to: [] }])} disabled={used.size >= groups.length}>
        <PlusIcon /> Add a list
      </Button>
    </div>
  );
}
