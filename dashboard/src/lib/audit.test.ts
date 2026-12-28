import { describe, expect, it } from "vitest";
import { actorOf, changes, objectHref, shown, snapshotName } from "./audit";

describe("the audit log", () => {
  it("lists only the fields a change touched", () => {
    expect(changes({ name: "a", models: ["x"], blocked: false }, { name: "b", models: ["x"], blocked: false, team_id: "t" })).toEqual([
      { field: "name", before: "a", after: "b" },
      { field: "team_id", before: undefined, after: "t" },
    ]);
  });

  it("shows what was made, or removed, as every field it had", () => {
    expect(changes(null, { name: "a" })).toEqual([{ field: "name", before: undefined, after: "a" }]);
    expect(changes({ name: "a" }, null)).toEqual([{ field: "name", before: "a", after: undefined }]);
  });

  it("treats anything but an object as one value", () => {
    expect(changes(null, null)).toEqual([]);
    expect(changes(["a"], ["a", "b"])).toEqual([{ field: "", before: ["a"], after: ["a", "b"] }]);
  });

  it("names who acted", () => {
    expect(actorOf({ actor_type: "master_key", actor_id: "master" }).kind).toBe("master");
    expect(actorOf({ actor_type: "user", actor_id: "u1" })).toEqual({ kind: "user", id: "u1" });
    expect(actorOf({ actor_type: "key", actor_id: "k1" }).kind).toBe("key");
  });

  it("links to what has a page", () => {
    expect(objectHref("key", "k1")).toBe("/keys/k1");
    expect(objectHref("budget", "b1")).toBe("/budgets/b1");
    expect(objectHref("policy", "p1")).toBe("/policies/p1");
    expect(objectHref("project", "p2")).toBe("/projects/p2");
    expect(objectHref("customer", "c1")).toBe("/customers/c1");
    expect(objectHref("router_settings", "instance")).toBe("/routing");
    expect(objectHref("price_override", "openai/gpt")).toBeUndefined();
  });

  it("shows values briefly", () => {
    expect(shown(undefined)).toBe("—");
    expect(shown(null)).toBe("none");
    expect(shown("x")).toBe("x");
    expect(shown({ a: 1 })).toBe('{"a":1}');
  });

  it("names a thing with no page of its own by what the entry recorded of it", () => {
    expect(snapshotName("credential", null, { name: "openai-prod", has_api_key: true })).toBe("openai-prod");
    expect(snapshotName("credential", { name: "gone" }, null)).toBe("gone");
    expect(snapshotName("credential", { name: "old" }, { name: "new" })).toBe("new");
    expect(snapshotName("model", null, { model_group: "gpt", model: "gpt-4o" })).toBe("gpt · gpt-4o");
    expect(snapshotName("sso_provider", null, { id: "okta" })).toBeUndefined();
    expect(snapshotName("rate_limit", null, { name: "  " })).toBeUndefined();
    expect(snapshotName("cache", null, ["a"])).toBeUndefined();
  });
});
