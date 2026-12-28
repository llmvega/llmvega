import { aliasesOf, CACHE_CONTROLS, createBody, emptyValues, metadataOf, updateBody, valuesOf } from "./key-form";
import type { ApiKey } from "./status";

const key: ApiKey = {
  id: "k1",
  name: "search",
  key_prefix: "sk-lv-abcd",
  key_last4: "wxyz",
  models: ["gpt-4o"],
  scopes: ["inference"],
  aliases: { "gpt-4": "gpt-4o" },
  allowed_ips: [],
  allowed_cache_controls: null,
  store_bodies: "default",
  enforced_params: [],
  blocked: false,
  metadata: { owner: "search" },
  created_at: "2026-11-01T00:00:00Z",
  created_by: "user:u1",
  updated_at: "2026-11-01T00:00:00Z",
  rotation_count: 0,
  rotation_interval_secs: 2_592_000,
  rotation_grace_secs: 86_400,
};

describe("keeping prompts", () => {
  it("is sent when made and only when changed", () => {
    expect(createBody(emptyValues()).store_bodies).toBe("default");
    const was = valuesOf({ ...key, store_bodies: "on" });
    expect(was.store_bodies).toBe("on");
    expect(updateBody(was, was).store_bodies).toBeUndefined();
    expect(updateBody({ ...was, store_bodies: "off" }, was)).toEqual({ store_bodies: "off" });
    expect(valuesOf({ ...key, store_bodies: "something else" }).store_bodies).toBe("default");
  });
});

describe("whose key it is", () => {
  it("names another person only when chosen, and never for a service account", () => {
    expect(createBody(emptyValues())).not.toHaveProperty("user_id");
    expect(createBody({ ...emptyValues(), owner: "person", user_id: "u2" })).toMatchObject({ user_id: "u2", service_account: false });
    expect(createBody({ ...emptyValues(), owner: "service", user_id: "u2" })).not.toHaveProperty("user_id");
  });
});

describe("the key form", () => {
  it("reads aliases one per line, and refuses lines that are not pairs", () => {
    expect(aliasesOf("gpt-4 = gpt-4o\n\n  claude=claude-sonnet ")).toEqual({ "gpt-4": "gpt-4o", claude: "claude-sonnet" });
    expect(aliasesOf("gpt-4")).toBeNull();
    expect(aliasesOf("= gpt-4o")).toBeNull();
    expect(aliasesOf("gpt-4 =")).toBeNull();
  });

  it("takes metadata as a JSON object only", () => {
    expect(metadataOf("")).toEqual({});
    expect(metadataOf('{"a": 1}')).toEqual({ a: 1 });
    expect(metadataOf("[1]")).toBeNull();
    expect(metadataOf("{nope")).toBeNull();
  });

  it("asks for the scopes chosen, and a service account when chosen", () => {
    const v = { ...emptyValues(), admin: "read" as const, owner: "service" as const, expires_in: "30d" };
    const body = createBody(v);
    expect(body.scopes).toEqual(["inference", "admin:read"]);
    expect(body.service_account).toBe(true);
    expect(body.expires_in).toBe("30d");
    expect(body.allowed_cache_controls).toBeNull();
    expect(createBody({ ...emptyValues(), expires_in: "never" }).expires_in).toBeNull();
  });

  it("sends only what changed when editing, so a key's owner can rename it", () => {
    const was = valuesOf(key);
    expect(updateBody(was, was)).toEqual({});
    expect(updateBody({ ...was, name: "search-prod" }, was)).toEqual({ name: "search-prod" });
    expect(updateBody({ ...was, models: ["gpt-4o", "claude-*"] }, was)).toEqual({ models: ["gpt-4o", "claude-*"] });
  });

  it("cannot remove a name, and says never to remove an expiry", () => {
    const was = valuesOf(key);
    expect(updateBody({ ...was, name: "" }, was)).toEqual({});
    expect(updateBody({ ...was, expires_in: "never" }, was)).toEqual({ expires_at: null });
    expect(updateBody({ ...was, expires_in: "7d" }, was)).toEqual({ expires_in: "7d" });
  });

  it("stops rotation when its interval is emptied", () => {
    const was = valuesOf(key);
    expect(was.rotation_interval).toBe("30d");
    expect(updateBody({ ...was, rotation_interval: "" }, was)).toEqual({ rotation_interval: null });
  });

  it("returns to any cache control by naming them all", () => {
    const limited = valuesOf({ ...key, allowed_cache_controls: ["no-cache"] });
    expect(updateBody({ ...limited, limit_cache_controls: false }, limited)).toEqual({ allowed_cache_controls: [...CACHE_CONTROLS] });
  });
});
