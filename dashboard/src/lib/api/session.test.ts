import { holds, holdsAt, type Me } from "./session";

const me = (over: Partial<Me>): Me => ({ is_master: false, scopes: ["admin"], grants: [], user: null, key_id: null, ...over });
const grant = (permissions: string[]) => ({ role_id: "r", scope_type: "team", scope_id: "t", permissions });

describe("what the dashboard shows someone", () => {
  it("follows their grants: a permission named exactly, or *", () => {
    expect(holds(me({ grants: [grant(["keys:read"])] }), "keys:read")).toBe(true);
    expect(holds(me({ grants: [grant(["keys:read"])] }), "keys:write")).toBe(false);
    expect(holds(me({ grants: [grant(["*"])] }), "teams:write")).toBe(true);
  });

  it("is limited by the credential in use, as the gateway limits it", () => {
    const owner = [grant(["*"])];
    expect(holds(me({ scopes: ["inference"], grants: owner }), "keys:read")).toBe(false);
    expect(holds(me({ scopes: ["admin:read"], grants: owner }), "keys:read")).toBe(true);
    expect(holds(me({ scopes: ["admin:read"], grants: owner }), "keys:write")).toBe(false);
    expect(holds(me({ scopes: ["admin:keys:write"], grants: owner }), "keys:write")).toBe(true);
  });

  it("is everything for the master key", () => {
    expect(holds(me({ is_master: true, scopes: [] }), "anything:write")).toBe(true);
  });
});

describe("what someone may do to one thing", () => {
  const at = (scope_type: string, scope_id: string | null, permissions = ["teams:write"]) => ({ role_id: "r", scope_type, scope_id, permissions });
  const team = { type: "team", id: "t1", org: "o1" } as const;

  it("follows the scope above it, as the gateway does", () => {
    expect(holdsAt(me({ grants: [at("instance", null)] }), "teams:write", team)).toBe(true);
    expect(holdsAt(me({ grants: [at("organization", "o1")] }), "teams:write", team)).toBe(true);
    expect(holdsAt(me({ grants: [at("organization", "o2")] }), "teams:write", team)).toBe(false);
    expect(holdsAt(me({ grants: [at("team", "t1")] }), "teams:write", team)).toBe(true);
    expect(holdsAt(me({ grants: [at("team", "t1")] }), "teams:write", { type: "project", id: "p1", team: "t1", org: "o1" })).toBe(true);
  });

  it("does not reach upward: an organization's admin is not the instance's", () => {
    const orgAdmin = me({ grants: [at("organization", "o1", ["*"])] });
    expect(holdsAt(orgAdmin, "organizations:write", { type: "organization", id: "o1" })).toBe(true);
    expect(holdsAt(orgAdmin, "organizations:write", { type: "instance" })).toBe(false);
    expect(holdsAt(me({ grants: [at("team", "t1")] }), "teams:write", { type: "organization", id: "o1" })).toBe(false);
  });

  it("is limited by the credential in use", () => {
    expect(holdsAt(me({ scopes: ["admin:read"], grants: [at("instance", null, ["*"])] }), "teams:write", team)).toBe(false);
  });
});
