import { describe, expect, it } from "vitest";
import { fractionToPercent, percentToFraction, providerLabel } from "./pricing";

describe("discounts and margins as percentages", () => {
  it("turns what people type into exact fractions", () => {
    expect(percentToFraction("10")).toBe("0.1");
    expect(percentToFraction("7.5")).toBe("0.075");
    expect(percentToFraction("0")).toBe("0");
    expect(percentToFraction("100")).toBe("1");
    expect(percentToFraction("250")).toBe("2.5");
    expect(percentToFraction(" 0.01 ")).toBe("0.0001");
    expect(percentToFraction("33.333")).toBe("0.33333");
    for (const bad of ["", "-1", "1e2", "abc", "1.", ".5"]) expect(percentToFraction(bad)).toBeNull();
  });

  it("shows the gateway's fractions as percentages", () => {
    expect(fractionToPercent("0.5000000000")).toBe("50%");
    expect(fractionToPercent("0.0750000000")).toBe("7.5%");
    expect(fractionToPercent("1")).toBe("100%");
    expect(fractionToPercent("2.5")).toBe("250%");
    expect(fractionToPercent("0")).toBe("0%");
    expect(fractionToPercent("0.0001")).toBe("0.01%");
    expect(fractionToPercent(null)).toBe("—");
  });

  it("names every other provider", () => {
    expect(providerLabel("*")).toBe("Every other provider");
    expect(providerLabel("openai")).toBe("openai");
  });
});
