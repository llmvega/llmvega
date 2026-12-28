import { describe, expect, it } from "vitest";
import { differences, formOf, problems, settingsOf, type RoutingSettings } from "./routing";

const FILE: RoutingSettings = {
  strategy: "simple-shuffle",
  num_retries: 2,
  retry_backoff_ms: 500,
  max_backoff_ms: 10000,
  timeout_ms: 600000,
  stream_timeout_ms: 120000,
  allowed_fails: 3,
  cooldown_secs: 60,
  max_cooldown_secs: 600,
  half_open_probes: 1,
  max_fallbacks: 5,
  latency_buffer: 0.1,
  enable_tag_filtering: false,
  queue_timeout_ms: 0,
  total_timeout_ms: 0,
  model_group_alias: { "old-gpt": "gpt", quiet: { model: "claude", hidden: true } },
  retry_policy: { rate_limited: 4 },
  allowed_fails_policy: {},
  fallbacks: { gpt: ["claude"] },
  context_window_fallbacks: {},
  content_policy_fallbacks: {},
  default_fallbacks: [],
};
const GROUPS = ["gpt", "claude", "big"];

describe("routing settings", () => {
  it("round-trips through the form, in seconds and percentages where people think in them", () => {
    const f = formOf(FILE);
    expect(f.timeout_secs).toBe("600");
    expect(f.latency_buffer_percent).toBe("10");
    expect(f.fallbacks).toEqual([{ group: "gpt", to: ["claude"] }]);
    expect(problems(f, GROUPS)).toEqual({});
    expect(settingsOf(f)).toEqual(FILE);
    expect(f.total_timeout_secs).toBe("");
    expect(settingsOf({ ...f, total_timeout_secs: "90" }).total_timeout_ms).toBe(90000);
    expect(problems({ ...f, total_timeout_secs: "soon" }, GROUPS)).toHaveProperty("total_timeout_secs");
  });

  it("checks what the gateway would refuse", () => {
    const f = formOf(FILE);
    expect(problems({ ...f, max_backoff_ms: "100" }, GROUPS)).toHaveProperty("max_backoff_ms");
    expect(problems({ ...f, timeout_secs: "0" }, GROUPS)).toHaveProperty("timeout_secs");
    expect(problems({ ...f, half_open_probes: "0" }, GROUPS)).toHaveProperty("half_open_probes");
    expect(problems({ ...f, fallbacks: [{ group: "gpt", to: ["gpt"] }] }, GROUPS).fallbacks).toBe("`gpt` cannot fall back to itself.");
    expect(problems({ ...f, fallbacks: [{ group: "gpt", to: ["nowhere"] }] }, GROUPS).fallbacks).toBe("There is no group `nowhere`.");
    expect(problems({ ...f, fallbacks: [{ group: "gpt", to: ["big"] }, { group: "gpt", to: ["claude"] }] }, GROUPS).fallbacks).toBe("`gpt` has two lists.");
    expect(problems({ ...f, retry_policy: { timeout: "x" } }, GROUPS)).toHaveProperty("retry_policy");
  });

  it("edits aliases as rows, hidden ones kept apart, and checks them", () => {
    const f = formOf(FILE);
    expect(f.aliases).toEqual([
      { name: "old-gpt", to: "gpt", hidden: false },
      { name: "quiet", to: "claude", hidden: true },
    ]);
    const added = settingsOf({ ...f, aliases: [...f.aliases, { name: " fast ", to: "big", hidden: false }] });
    expect(added.model_group_alias).toEqual({ "old-gpt": "gpt", quiet: { model: "claude", hidden: true }, fast: "big" });
    expect(differences(FILE, added)).toEqual(["model_group_alias"]);
    const bad = (name: string, to: string) => problems({ ...f, aliases: [...f.aliases, { name, to, hidden: false }] }, GROUPS).aliases;
    expect(bad("", "gpt")).toBe("Give each alias a name.");
    expect(bad("claude", "gpt")).toBe("A model group is called `claude` already.");
    expect(bad("quiet", "gpt")).toBe("`quiet` is there twice.");
    expect(bad("new", "")).toBe("Choose the group `new` stands for.");
    expect(bad("new", "gone")).toBe("There is no group `gone`.");
  });

  it("leaves out empty per-error counts and says what changed", () => {
    const f = { ...formOf(FILE), retry_policy: { rate_limited: "4", timeout: "" }, num_retries: "0" };
    const s = settingsOf(f);
    expect(s.retry_policy).toEqual({ rate_limited: 4 });
    expect(differences(FILE, s)).toEqual(["num_retries"]);
    expect(differences(FILE, { ...FILE, fallbacks: {} })).toEqual(["fallbacks"]);
    expect(differences(FILE, { ...FILE, allowed_fails_policy: undefined })).toEqual([]);
  });
});
