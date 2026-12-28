import { describe, expect, it } from "vitest";
import type { Me } from "./api/session";
import { reachOf, reachText } from "./scope";

const me = (grants: Me["grants"], is_master = false): Me => ({ grants, is_master, scopes: ["admin"] });
const grant = (scope_type: string, scope_id: string | null, permissions = ["usage:read"]) => ({ role_id: "r", scope_type, scope_id, permissions });
const names = (kind: string, id: string) => ({ o1: "Acme", t1: "Research", p1: "Search" })[id] ?? `${kind}-${id}`;

describe("what someone sees", () => {
  it("reaches the instance, scopes, or only what is theirs", () => {
    expect(reachOf(me([], true), "usage:read")).toEqual({ kind: "instance" });
    expect(reachOf(me([grant("instance", null)]), "usage:read")).toEqual({ kind: "instance" });
    expect(reachOf(me([grant("organization", "o1"), grant("team", "t1"), grant("team", "t1")]), "usage:read")).toEqual({
      kind: "scoped",
      organizations: ["o1"],
      teams: ["t1"],
      projects: [],
      own: false,
    });
    expect(reachOf(me([grant("instance", null, ["keys:read"])]), "usage:read")).toEqual({ kind: "none" });
    expect(reachOf(me([]), "keys:read", true)).toEqual({ kind: "own" });
    expect(reachOf(me([grant("team", "t1", ["*"])]), "keys:read", true)).toMatchObject({ kind: "scoped", own: true });
  });

  it("says it in a sentence, naming each place", () => {
    expect(reachText({ kind: "instance" }, "usage", names)).toBeUndefined();
    expect(reachText({ kind: "own" }, "keys", names)).toBe("You see your own keys.");
    expect(reachText({ kind: "none" }, "usage", names)).toBe("You see no usage here.");
    expect(reachText({ kind: "scoped", organizations: ["o1"], teams: [], projects: [], own: false }, "usage", names)).toBe("You see usage of Acme (organization).");
    expect(reachText({ kind: "scoped", organizations: ["o1"], teams: ["t1"], projects: ["p1"], own: true }, "keys", names)).toBe(
      "You see keys of Acme (organization), Research (team) and Search (project), and your own.",
    );
  });
});
