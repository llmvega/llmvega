import { describe, expect, it } from "vitest";
import { settingsBody, settingsValues } from "./group-settings";

describe("group settings", () => {
  it("leave everything to the gateway when nothing is set", () => {
    const v = settingsValues(undefined);
    expect(v).toEqual({ description: "", cache: "inherit", mode: "inherit", ttl: "" });
    expect(settingsBody("g", v)).toEqual({ name: "g", description: null, cache_enabled: null, cache_mode: null, cache_ttl_secs: null });
  });

  it("round-trip what is saved", () => {
    const saved = { name: "g", description: "For tests", cache_enabled: false, cache_mode: "default_off", cache_ttl_secs: 60, created_by: "x", created_at: "", updated_at: "" };
    const v = settingsValues(saved);
    expect(v).toEqual({ description: "For tests", cache: "off", mode: "default_off", ttl: "60" });
    expect(settingsBody("g", v)).toEqual({ name: "g", description: "For tests", cache_enabled: false, cache_mode: "default_off", cache_ttl_secs: 60 });
  });
});
