// What part of the gateway someone sees. The API decides that for every request; this says it.

import type { Me } from "./api/session";

export type Reach =
  | { kind: "instance" }
  | { kind: "scoped"; organizations: string[]; teams: string[]; projects: string[]; own: boolean }
  | { kind: "own" }
  | { kind: "none" };

/**
 * Where `permission` reaches for this person: the whole instance, some organizations, teams and
 * projects, or only what is theirs. `ownFallback` is for what everyone sees of their own, as keys.
 */
export function reachOf(me: Me, permission: string, ownFallback = false): Reach {
  if (me.is_master) return { kind: "instance" };
  const grants = me.grants.filter((g) => g.permissions.some((p) => p === "*" || p === permission));
  if (grants.some((g) => g.scope_type === "instance")) return { kind: "instance" };
  const of = (type: string) => [...new Set(grants.filter((g) => g.scope_type === type && g.scope_id).map((g) => g.scope_id!))];
  const [organizations, teams, projects] = [of("organization"), of("team"), of("project")];
  if (organizations.length + teams.length + projects.length === 0) return ownFallback ? { kind: "own" } : { kind: "none" };
  return { kind: "scoped", organizations, teams, projects, own: ownFallback };
}

function list(names: string[]): string {
  if (names.length <= 1) return names.join("");
  return `${names.slice(0, -1).join(", ")} and ${names.at(-1)}`;
}

/**
 * A sentence saying what someone sees of `what` (`keys`, `usage`), naming each organization, team
 * and project by `name`. Nothing for those who see all of it.
 */
export function reachText(reach: Reach, what: string, name: (kind: "organization" | "team" | "project", id: string) => string): string | undefined {
  switch (reach.kind) {
    case "instance":
      return undefined;
    case "own":
      return `You see your own ${what}.`;
    case "none":
      return `You see no ${what} here.`;
    case "scoped": {
      const parts = [
        ...reach.organizations.map((id) => `${name("organization", id)} (organization)`),
        ...reach.teams.map((id) => `${name("team", id)} (team)`),
        ...reach.projects.map((id) => `${name("project", id)} (project)`),
      ];
      return `You see ${what} of ${list(parts)}${reach.own ? `, and your own` : ""}.`;
    }
  }
}
