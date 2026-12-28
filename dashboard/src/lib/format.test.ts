import { count, isoDay, money, percent, relative } from "./format";

describe("formatting", () => {
  it("keeps the precision of small amounts of money", () => {
    expect(money("12.5")).toBe("$12.50");
    expect(money(0)).toBe("$0.00");
    expect(money("0.000123")).toBe("$0.000123");
    expect(money(null)).toBe("$0.00");
    expect(money("not a number")).toBe("—");
  });

  it("counts, compactly when asked and large", () => {
    expect(count(1234)).toBe("1,234");
    expect(count(1234567, { compact: true })).toBe("1.2M");
    expect(count(999, { compact: true })).toBe("999");
  });

  it("shows rates as percentages", () => {
    expect(percent(0.0234)).toBe("2.3%");
    expect(percent(0.0004)).toBe("0.04%");
    expect(percent(null)).toBe("—");
  });

  it("says how long ago, or when", () => {
    const now = new Date("2026-11-10T12:00:00Z");
    expect(relative("2026-11-10T11:57:00Z", now)).toBe("3 minutes ago");
    expect(relative("2026-11-12T12:00:00Z", now)).toBe("in 2 days");
    expect(relative(null, now)).toBe("never");
  });

  it("writes days as the API reads them", () => {
    expect(isoDay(new Date("2026-03-04T23:59:59Z"))).toBe("2026-03-04");
  });
});
