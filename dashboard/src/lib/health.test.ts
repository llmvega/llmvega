import { stateOf, type DeploymentHealth } from "./health";

const d = (over: Partial<DeploymentHealth>): DeploymentHealth => ({
  id: "a",
  model_group: "g",
  provider: "openai",
  model: "m",
  breaker: "closed",
  cooldown_remaining_ms: null,
  in_flight: 0,
  latency_ms: null,
  recent_failures: 0,
  requests_this_minute: 0,
  tokens_this_minute: 0,
  health: null,
  ...over,
});
const check = (healthy: boolean) => ({ healthy, checked_at_ms: 1, latency_ms: 5, error: healthy ? null : "503" });

describe("a deployment's state", () => {
  it("is down when its breaker is open or its last check failed", () => {
    expect(stateOf(d({ breaker: "open", health: check(true) }))).toBe("down");
    expect(stateOf(d({ health: check(false) }))).toBe("down");
  });
  it("is recovering while probed, healthy when checked and closed, else unchecked", () => {
    expect(stateOf(d({ breaker: "half_open", health: check(true) }))).toBe("degraded");
    expect(stateOf(d({ health: check(true) }))).toBe("healthy");
    expect(stateOf(d({}))).toBe("unchecked");
  });
});
