import { api, data, type Schemas } from "./api/client";
import { isoDay } from "./format";

/** One row of `POST /admin/v1/usage:query`: the groupings asked for, then the metrics. */
export interface UsageRow {
  day?: string;
  model_group?: string | null;
  provider?: string | null;
  deployment?: string | null;
  key?: string | null;
  team?: string | null;
  spend?: string | null;
  requests?: number | null;
  successes?: number | null;
  failures?: number | null;
  total_tokens?: number | null;
  avg_latency_ms?: number | null;
}

export async function queryUsage(q: Schemas["UsageQuery"]): Promise<{ rows: UsageRow[]; truncated: boolean }> {
  const report = await data(api.POST("/admin/v1/usage:query", { body: q }));
  return { rows: report.data as UsageRow[], truncated: report.truncated };
}

/** Today and the first of this month, in UTC, which is how usage is totalled by day. */
export function monthToDate(now = new Date()) {
  const first = new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth(), 1));
  return { from: isoDay(first), to: isoDay(now), today: isoDay(now) };
}

/** Every day from `from` to `to`, so a chart shows days without requests as zero. */
export function daysBetween(from: string, to: string): string[] {
  const out: string[] = [];
  for (let d = new Date(`${from}T00:00:00Z`); isoDay(d) <= to; d.setUTCDate(d.getUTCDate() + 1)) out.push(isoDay(d));
  return out;
}

export const num = (v: string | number | null | undefined) => Number(v ?? 0) || 0;

/** Ranges offered on the usage page, all in whole UTC days up to today. */
export type RangePreset = "7d" | "30d" | "90d" | "month" | "last_month";

export function rangeOf(preset: RangePreset, now = new Date()): { from: string; to: string } {
  const today = new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth(), now.getUTCDate()));
  const back = (days: number) => isoDay(new Date(today.getTime() - (days - 1) * 86_400_000));
  switch (preset) {
    case "7d":
      return { from: back(7), to: isoDay(today) };
    case "30d":
      return { from: back(30), to: isoDay(today) };
    case "90d":
      return { from: back(90), to: isoDay(today) };
    case "month":
      return monthToDate(now);
    case "last_month": {
      const first = new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth() - 1, 1));
      const last = new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth(), 0));
      return { from: isoDay(first), to: isoDay(last) };
    }
  }
}

export type StackMetric = "spend" | "requests" | "total_tokens";

/** The rest, once the largest few have a series of their own. */
export const OTHER = "__other";
/** Rows with no value for the grouping, such as requests made without a team. */
export const NONE = "__none";

/**
 * Turns rows grouped by day and one dimension into a point per day, with the `top` largest groups
 * (over the whole range) as their own series and the others added together.
 */
export function stackByDay(rows: Record<string, unknown>[], dimension: string, metric: StackMetric, days: string[], top = 5) {
  const value = (r: Record<string, unknown>) => num(r[metric] as string | number | null);
  const groupOf = (r: Record<string, unknown>) => (r[dimension] == null || r[dimension] === "" ? NONE : String(r[dimension]));
  const totals = new Map<string, number>();
  for (const r of rows) totals.set(groupOf(r), (totals.get(groupOf(r)) ?? 0) + value(r));
  const ranked = [...totals.entries()].sort((a, b) => b[1] - a[1]);
  const own = new Set(ranked.slice(0, top).map(([g]) => g));
  const hasOther = ranked.length > top;
  const byDay = new Map<string, Record<string, number>>();
  for (const day of days) byDay.set(day, {});
  for (const r of rows) {
    const point = byDay.get(String(r.day));
    if (!point) continue;
    const group = own.has(groupOf(r)) ? groupOf(r) : OTHER;
    point[group] = (point[group] ?? 0) + value(r);
  }
  const keys = [...ranked.slice(0, top).map(([g]) => g), ...(hasOther ? [OTHER] : [])];
  const points = days.map((day) => {
    const p: Record<string, string | number> = { day };
    for (const k of keys) p[k] = byDay.get(day)?.[k] ?? 0;
    return p;
  });
  return { points, keys };
}
