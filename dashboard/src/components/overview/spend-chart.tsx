"use client";

import { Area, AreaChart, CartesianGrid, ResponsiveContainer, Tooltip, XAxis, YAxis } from "recharts";
import { money } from "@/lib/format";

export interface DayPoint {
  day: string;
  spend: number;
  requests: number;
}

export function SpendChart({ points }: { points: DayPoint[] }) {
  return (
    <div className="h-64 w-full" role="img" aria-label="Spend per day this month">
      <ResponsiveContainer>
        <AreaChart data={points} margin={{ top: 8, right: 8, bottom: 0, left: 0 }}>
          <defs>
            <linearGradient id="spend" x1="0" y1="0" x2="0" y2="1">
              <stop offset="0%" stopColor="var(--color-chart-1)" stopOpacity={0.35} />
              <stop offset="100%" stopColor="var(--color-chart-1)" stopOpacity={0} />
            </linearGradient>
          </defs>
          <CartesianGrid vertical={false} stroke="var(--color-border)" />
          <XAxis dataKey="day" tickFormatter={(d: string) => d.slice(8)} tickLine={false} axisLine={false} fontSize={12} stroke="var(--color-muted-foreground)" />
          <YAxis tickFormatter={(v: number) => money(v)} tickLine={false} axisLine={false} width={72} fontSize={12} stroke="var(--color-muted-foreground)" />
          <Tooltip
            contentStyle={{ background: "var(--color-popover)", border: "1px solid var(--color-border)", borderRadius: 8, fontSize: 12 }}
            formatter={(value, name) => (name === "spend" ? [money(Number(value)), "Spend"] : [value, "Requests"])}
            labelFormatter={(d) => String(d)}
          />
          <Area type="monotone" dataKey="spend" stroke="var(--color-chart-1)" fill="url(#spend)" strokeWidth={2} />
        </AreaChart>
      </ResponsiveContainer>
    </div>
  );
}
