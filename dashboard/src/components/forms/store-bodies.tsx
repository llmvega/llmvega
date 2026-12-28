"use client";

import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";

export type StoreBodies = "default" | "on" | "off";

/** What each choice means, as the dashboard says it. */
export const STORE_BODIES: Record<StoreBodies, string> = {
  default: "As the gateway is set up",
  on: "Keep them",
  off: "Never keep them",
};

export function storeBodiesOf(value: string | null | undefined): StoreBodies {
  return value === "on" || value === "off" ? value : "default";
}

/** Whether requests keep what was asked and answered. */
export function StoreBodiesSelect({ id, value, onChange, disabled }: { id: string; value: StoreBodies; onChange: (v: StoreBodies) => void; disabled?: boolean }) {
  return (
    <Select value={value} onValueChange={(v) => onChange(storeBodiesOf(v))} disabled={disabled}>
      <SelectTrigger id={id} aria-describedby={`${id}-hint`} className="sm:max-w-64">
        <SelectValue />
      </SelectTrigger>
      <SelectContent>
        {(Object.keys(STORE_BODIES) as StoreBodies[]).map((k) => (
          <SelectItem key={k} value={k}>
            {STORE_BODIES[k]}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  );
}
