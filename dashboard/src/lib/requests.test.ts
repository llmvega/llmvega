import { describe, expect, it } from "vitest";
import { costParts, promptCacheSaved, durationMs, firstTokenMs, guardrailOutcomes, logFilters, millis, windowStart } from "./requests";

describe("the request log", () => {
  it("starts a window that far before now, or not at all", () => {
    const now = new Date("2026-05-10T12:00:00Z");
    expect(windowStart("1h", now)).toBe("2026-05-10T11:00:00.000Z");
    expect(windowStart("7d", now)).toBe("2026-05-03T12:00:00.000Z");
    expect(windowStart("all", now)).toBeUndefined();
  });

  it("reads only the filters it knows from the address, without empty ones", () => {
    const params = new URLSearchParams("key_id=k1&model=gpt-4o&status=&nonsense=1&window=24h");
    expect(logFilters(params)).toEqual({ key_id: "k1", model: "gpt-4o" });
  });

  it("times a request, and its first token when it wrote one", () => {
    const r = { started_at: "2026-05-10T12:00:00.000Z", ended_at: "2026-05-10T12:00:02.500Z", first_token_at: "2026-05-10T12:00:00.300Z" };
    expect(durationMs(r)).toBe(2500);
    expect(firstTokenMs(r)).toBe(300);
    expect(firstTokenMs({ ...r, first_token_at: null })).toBeNull();
  });

  it("says a time in the unit that reads best", () => {
    expect(millis(850)).toBe("850 ms");
    expect(millis(2345)).toBe("2.35 s");
    expect(millis(12_345)).toBe("12.3 s");
    expect(millis(65_000)).toBe("1 min 5 s");
    expect(millis(120_000)).toBe("2 min");
    expect(millis(null)).toBe("—");
  });

  it("keeps only what is shaped like a guardrail's outcome", () => {
    const kept = { guardrail: "pii", phase: "pre_call", result: "masked", ms: 4 };
    expect(guardrailOutcomes([kept, { guardrail: "x" }, null, "nope"])).toEqual([kept]);
    expect(guardrailOutcomes(null)).toEqual([]);
  });
});

describe("a request's cost", () => {
  it("is shown by what it was made of, without what came to nothing", () => {
    expect(costParts({ input: "0.0010", output: "0.002", cache_read: "0", adjustment: "-0.0005", total: "0.0025" })).toEqual([
      { label: "Input", amount: 0.001 },
      { label: "Output", amount: 0.002 },
      { label: "Margins and discounts", amount: -0.0005 },
    ]);
    expect(costParts(null)).toEqual([]);
    expect(promptCacheSaved({ total: "1", cache_saved: "0.18" })).toBe(0.18);
    expect(promptCacheSaved({ total: "1" })).toBe(0);
    expect(promptCacheSaved("nonsense")).toBe(0);
  });
});
