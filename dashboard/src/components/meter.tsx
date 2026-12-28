import { cn } from "@/lib/utils";

/** How much of a limit is used, as a bar and in words. Past `warnAt` it turns amber, at the limit red. */
export function Meter({ label, used, limit, text, warnAt = 0.8 }: { label: string; used: number; limit: number | null; text: string; warnAt?: number }) {
  const fraction = limit && limit > 0 ? Math.min(used / limit, 1) : 0;
  const tone = !limit ? "bg-muted-foreground/40" : used >= limit ? "bg-destructive" : fraction >= warnAt ? "bg-amber-500" : "bg-primary";
  return (
    <div className="grid min-w-40 gap-1">
      <div
        role="meter"
        aria-label={label}
        aria-valuemin={0}
        aria-valuemax={limit ?? undefined}
        aria-valuenow={used}
        aria-valuetext={text}
        className="h-2 w-full overflow-hidden rounded-full bg-muted"
      >
        <div className={cn("h-full rounded-full transition-[width]", tone)} style={{ width: `${limit ? Math.max(fraction * 100, used > 0 ? 2 : 0) : 0}%` }} />
      </div>
      <span className="text-xs text-muted-foreground tabular-nums">{text}</span>
    </div>
  );
}
