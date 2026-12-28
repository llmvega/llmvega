import { describe, expect, it } from "vitest";
import { describeBackend, formOf, hiddenSecrets, problems, settingsOf, type CacheView } from "./cache";

describe("cache settings", () => {
  it("asks for every hidden secret again, and never sends one back", () => {
    const shown: CacheView = {
      enabled: true,
      backend: "redis",
      source: "runtime",
      redis: { mode: "sentinel", urls: ["redis://s1:26379 (credentials hidden)", "redis://s2:26379"], master_name: "m", password: "(hidden)" },
    };
    const secrets = hiddenSecrets(shown);
    expect(secrets).toEqual(["redis_urls", "redis_password"]);
    const f = formOf(shown);
    expect(f.redis_urls).toEqual([]);
    expect(f.redis_password).toBe("");
    const p = problems(f, secrets);
    expect(p.redis_urls).toMatch(/again/);
    expect(p.redis_password).toMatch(/again/);
    const filled = { ...f, redis_urls: ["redis://:pw@s1:26379", "redis://s2:26379"], redis_password: "master" };
    expect(problems(filled, secrets)).toEqual({});
    expect(JSON.stringify(settingsOf(filled))).not.toContain("hidden");
    expect(settingsOf(filled).redis).toMatchObject({ mode: "sentinel", master_name: "m", password: "master" });
  });

  it("checks sizes and times as the gateway would", () => {
    const f = formOf({ enabled: true, backend: "memory", source: "file" });
    expect(problems(f)).toEqual({});
    expect(settingsOf(f)).toMatchObject({ backend: "memory", ttl_secs: 3600, max_entry_bytes: 4 * 1024 * 1024, max_bytes: 256 * 1024 * 1024 });
    expect(problems({ ...f, ttl_secs: "90000" })).toHaveProperty("ttl_secs");
    expect(problems({ ...f, call_types: [] })).toHaveProperty("call_types");
    expect(problems({ ...f, backend: "disk" })).toHaveProperty("disk_path");
    expect(problems({ ...f, backend: "azure", azure_account: "a", azure_container: "c" })).toHaveProperty("azure_access_key");
    expect(settingsOf({ ...f, enabled: false })).toEqual({ enabled: false });
  });

  it("says where answers are kept", () => {
    expect(describeBackend({ enabled: false })).toBe("Off");
    expect(describeBackend({ enabled: true, backend: "redis" })).toBe("Redis, the gateway's own server");
    expect(describeBackend({ enabled: true, backend: "s3", s3: { bucket: "b", region: "r" } })).toBe("S3 bucket b");
  });
});
