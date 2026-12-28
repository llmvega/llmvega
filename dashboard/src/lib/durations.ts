// The gateway's duration strings: a number and a unit, such as `90m`, `12h`, `30d` or `2w`.
export const DURATION = /^[1-9][0-9]*(s|m|h|d|w)$/;

export function durationProblem(value: string): string | undefined {
  return value === "" || DURATION.test(value) ? undefined : "Use a number and a unit, such as 90m, 12h, 30d or 2w.";
}

/** Seconds as the largest whole unit: 2592000 → "30d". */
export function secondsToDuration(secs: number | null | undefined): string {
  if (!secs) return "";
  for (const [unit, size] of [
    ["w", 604_800],
    ["d", 86_400],
    ["h", 3_600],
    ["m", 60],
  ] as const) {
    if (secs % size === 0) return `${secs / size}${unit}`;
  }
  return `${secs}s`;
}
