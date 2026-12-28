import { NONE, OTHER, rangeOf, stackByDay } from "./usage";

describe("usage ranges", () => {
  const now = new Date("2026-03-10T15:00:00Z");
  it("count today as one of the days", () => {
    expect(rangeOf("7d", now)).toEqual({ from: "2026-03-04", to: "2026-03-10" });
    expect(rangeOf("30d", now).from).toBe("2026-02-09");
  });
  it("know where months begin and end", () => {
    expect(rangeOf("month", now)).toMatchObject({ from: "2026-03-01", to: "2026-03-10" });
    expect(rangeOf("last_month", now)).toEqual({ from: "2026-02-01", to: "2026-02-28" });
    expect(rangeOf("last_month", new Date("2026-01-05T00:00:00Z"))).toEqual({ from: "2025-12-01", to: "2025-12-31" });
  });
});

describe("stacking usage by day", () => {
  const days = ["2026-03-01", "2026-03-02"];
  const rows = [
    { day: "2026-03-01", team: "a", spend: "5" },
    { day: "2026-03-01", team: "b", spend: "1" },
    { day: "2026-03-02", team: "a", spend: "2" },
    { day: "2026-03-02", team: "c", spend: "0.5" },
    { day: "2026-03-02", team: null, spend: "3" },
  ];

  it("gives the largest their own series and adds the rest together", () => {
    const { points, keys } = stackByDay(rows, "team", "spend", days, 2);
    expect(keys).toEqual(["a", NONE, OTHER]);
    expect(points).toEqual([
      { day: "2026-03-01", a: 5, [NONE]: 0, [OTHER]: 1 },
      { day: "2026-03-02", a: 2, [NONE]: 3, [OTHER]: 0.5 },
    ]);
  });

  it("shows days without usage as zero, and needs no 'other' when everything fits", () => {
    const { points, keys } = stackByDay([{ day: "2026-03-02", team: "a", spend: "1" }], "team", "spend", days);
    expect(keys).toEqual(["a"]);
    expect(points[0]).toEqual({ day: "2026-03-01", a: 0 });
  });
});
