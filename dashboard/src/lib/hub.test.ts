import { describe, expect, it } from "vitest";
import { capabilitiesOf, capabilityLabel, filterHub, formatPerMillion, formatTokens, sortHub, type HubModel } from "./hub";

const m = (name: string, over: Partial<HubModel> = {}): HubModel => ({ name, mode: "chat", providers: ["openai"], deployments: 1, supports: [], tags: [], ...over });

describe("model hub", () => {
  it("shows prices so that small ones stay apart and none reads as zero", () => {
    expect(formatPerMillion("0.165")).toBe("$0.165");
    expect(formatPerMillion("15")).toBe("$15");
    expect(formatPerMillion("2.5")).toBe("$2.5");
    expect(formatPerMillion("0.0375")).toBe("$0.0375");
    expect(formatPerMillion("0.0000123")).toBe("$0.0000123");
    expect(formatPerMillion("0")).toBe("Free");
    expect(formatPerMillion(null)).toBe("—");
    expect(formatPerMillion("not a number")).toBe("—");
  });

  it("shows token counts as sizes", () => {
    expect(formatTokens(128000)).toBe("128K");
    expect(formatTokens(200000)).toBe("200K");
    expect(formatTokens(1048576)).toBe("1M");
    expect(formatTokens(1500000)).toBe("1.5M");
    expect(formatTokens(8192)).toBe("8.2K");
    expect(formatTokens(512)).toBe("512");
    expect(formatTokens(undefined)).toBe("—");
  });

  it("names capabilities as people say them", () => {
    expect(capabilityLabel("function_calling")).toBe("Tools");
    expect(capabilityLabel("supports_something_new")).toBe("Something new");
    expect(capabilitiesOf([m("a", { supports: ["prompt_caching", "vision", "zeta"] }), m("b", { supports: ["vision", "alpha"] })])).toEqual([
      "vision",
      "prompt_caching",
      "alpha",
      "zeta",
    ]);
  });

  it("finds models by name, provider, tag, mode and capability", () => {
    const all = [m("gpt-4o", { supports: ["vision"] }), m("claude", { providers: ["anthropic"], tags: ["fast"] }), m("embed", { mode: "embedding" })];
    expect(filterHub(all, { text: "anthro" }).map((x) => x.name)).toEqual(["claude"]);
    expect(filterHub(all, { text: "FAST" }).map((x) => x.name)).toEqual(["claude"]);
    expect(filterHub(all, { mode: "embedding" }).map((x) => x.name)).toEqual(["embed"]);
    expect(filterHub(all, { capability: "vision" }).map((x) => x.name)).toEqual(["gpt-4o"]);
    expect(filterHub(all, {})).toHaveLength(3);
  });

  it("sorts cheapest or longest first, with the unknown last", () => {
    const all = [m("c", { input_per_million: "3", max_input_tokens: 8000 }), m("a"), m("b", { input_per_million: "0.5", max_input_tokens: 200000 })];
    expect(sortHub(all, "input").map((x) => x.name)).toEqual(["b", "c", "a"]);
    expect(sortHub(all, "context").map((x) => x.name)).toEqual(["b", "c", "a"]);
    expect(sortHub(all, "name").map((x) => x.name)).toEqual(["a", "b", "c"]);
  });
});
