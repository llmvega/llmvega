"use client";

import { Bar, BarChart, CartesianGrid, Legend, ResponsiveContainer, Tooltip, XAxis, YAxis } from "recharts";
import { count, money } from "@/lib/format";

export interface Series {
  key: string;
  label: string;
}

const COLORS = ["var(--color-chart-1)", "var(--color-chart-2)", "var(--color-chart-3)", "var(--color-chart-4)", "var(--color-chart-5)", "var(--color-muted-foreground)"];

/** A value per day, stacked by series: the largest few and the rest together. */
export function BreakdownChart({
  points,
  series,
  metric,
  label,
}: {
  points: Record<string, string | number>[];
  series: Series[];
  metric: "spend" | "requests" | "total_tokens";
  label: string;
}) {
  const format = (v: number) => (metric === "spend" ? money(v) : count(v, { compact: true }));
  return (
    <div className="h-72 w-full" role="img" aria-label={label}>
      <ResponsiveContainer>
        <BarChart data={points} margin={{ top: 8, right: 8, bottom: 0, left: 0 }}>
          <CartesianGrid vertical={false} stroke="var(--color-border)" />
          <XAxis dataKey="day" tickFormatter={(d: string) => d.slice(5)} tickLine={false} axisLine={false} fontSize={12} stroke="var(--color-muted-foreground)" minTickGap={16} />
          <YAxis tickFormatter={format} tickLine={false} axisLine={false} width={72} fontSize={12} stroke="var(--color-muted-foreground)" />
          <Tooltip
            cursor={{ fill: "var(--color-muted)" }}
            contentStyle={{ background: "var(--color-popover)", border: "1px solid var(--color-border)", borderRadius: 8, fontSize: 12 }}
            formatter={(value, name) => [format(Number(value)), series.find((s) => s.key === name)?.label ?? String(name)]}
          />
          {series.length > 1 && <Legend formatter={(name) => series.find((s) => s.key === name)?.label ?? name} wrapperStyle={{ fontSize: 12 }} />}
          {series.map((s, i) => (
            <Bar key={s.key} dataKey={s.key} stackId="a" fill={COLORS[i % COLORS.length]} />
          ))}
        </BarChart>
      </ResponsiveContainer>
    </div>
  );
}
