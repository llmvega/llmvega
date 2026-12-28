import { describeWindow, effectiveLimit, isMoney } from "./budgets";

describe("a budget's window in words", () => {
  it("names the period and, from a day up, whose clock it follows", () => {
    expect(describeWindow("1mo", "Europe/Paris")).toBe("Every month, Europe/Paris");
    expect(describeWindow("14d", "UTC")).toBe("Every 14 days");
    expect(describeWindow("12h", "Asia/Tokyo")).toBe("Every 12 hours");
    expect(describeWindow(null, "UTC")).toBe("Never starts again");
  });
});

describe("amounts of money", () => {
  it("are plain non-negative decimals", () => {
    expect(isMoney("250")).toBe(true);
    expect(isMoney("12.50")).toBe(true);
    expect(isMoney("-1")).toBe(false);
    expect(isMoney("1e3")).toBe(false);
    expect(isMoney("$5")).toBe(false);
  });
});

describe("the limit as it stands", () => {
  const now = new Date("2026-03-10T00:00:00Z");
  it("adds a temporary increase only until it runs out", () => {
    const b = { max_budget: "100.0000", temp_increase: "25", temp_increase_expires_at: "2026-03-11T00:00:00Z" };
    expect(effectiveLimit(b, now)).toBe(125);
    expect(effectiveLimit({ ...b, temp_increase_expires_at: "2026-03-09T00:00:00Z" }, now)).toBe(100);
    expect(effectiveLimit({ max_budget: null }, now)).toBeNull();
  });
});
