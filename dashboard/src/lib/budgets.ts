/** How often a budget starts again, as the gateway takes it (`12h`, `1d`, `2w`, `1mo`, `1y`). */
export const PERIODS = [
  { value: "1d", label: "Every day" },
  { value: "7d", label: "Every week" },
  { value: "1mo", label: "Every month" },
  { value: "1y", label: "Every year" },
  { value: "never", label: "Never" },
  { value: "custom", label: "Another length" },
] as const;

const UNITS: Record<string, [string, string]> = {
  h: ["hour", "hours"],
  d: ["day", "days"],
  w: ["week", "weeks"],
  mo: ["month", "months"],
  y: ["year", "years"],
};

/** A budget's window in words: "Every month, Europe/Paris", "Every 14 days", "Never starts again". */
export function describeWindow(duration: string | null | undefined, timezone?: string | null): string {
  if (!duration) return "Never starts again";
  const m = /^(\d+)(h|d|w|mo|y)$/.exec(duration.trim());
  if (!m) return duration;
  const n = Number(m[1]);
  const [one, many] = UNITS[m[2]!]!;
  const every = n === 1 ? `Every ${one}` : `Every ${n} ${many}`;
  // Hours run on the clock everywhere; days and longer follow the budget's own midnight.
  return timezone && timezone !== "UTC" && m[2] !== "h" ? `${every}, ${timezone}` : every;
}

/** A non-negative amount of dollars, as the gateway reads it. */
export function isMoney(text: string): boolean {
  return /^\d+(\.\d+)?$/.test(text.trim());
}

/** The limit as it stands now: the limit, plus a temporary increase until it runs out. */
export function effectiveLimit(
  budget: { max_budget?: string | null; temp_increase?: string | null; temp_increase_expires_at?: string | null },
  now = new Date(),
): number | null {
  if (!budget.max_budget) return null;
  const extra = budget.temp_increase && budget.temp_increase_expires_at && new Date(budget.temp_increase_expires_at) > now ? Number(budget.temp_increase) : 0;
  return Number(budget.max_budget) + extra;
}
