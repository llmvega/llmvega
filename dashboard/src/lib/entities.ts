"use client";

import { useQueries, useQuery } from "@tanstack/react-query";
import { displayName } from "@/components/keys/status";
import { api, data } from "./api/client";
import { useSession } from "./api/session";

/**
 * What budgets, rate limits and usage can be about. `team_member` and `organization_member` are
 * named `<team or organization id>:<user id>`; a customer by the ID requests send for it.
 */
export const ENTITY_TYPES = [
  "key",
  "user",
  "team",
  "team_member",
  "project",
  "organization",
  "organization_member",
  "customer",
  "tag",
] as const;

/** Budgets can also be about a provider, one deployment, or everyone in an access group. */
export const BUDGET_TYPES = [...ENTITY_TYPES, "provider", "deployment", "access_group"] as const;
export type EntityType = (typeof BUDGET_TYPES)[number];

export const ENTITY_LABEL: Record<string, string> = {
  key: "Key",
  user: "Person",
  team: "Team",
  team_member: "Member of a team",
  project: "Project",
  organization: "Organization",
  organization_member: "Member of an organization",
  customer: "Customer",
  tag: "Tag",
  provider: "Provider",
  access_group: "Access group",
  model_group: "Model",
  deployment: "Deployment",
  call_type: "Call type",
};

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

/** Where an entity's own page is, when it has one. */
export function entityHref(kind: string, id: string): string | undefined {
  const [first] = id.split(":");
  switch (kind) {
    case "key":
      return `/keys/${id}`;
    case "user":
      return `/users/${id}`;
    case "team":
    case "team_member":
      return `/teams/${first}`;
    case "organization":
    case "organization_member":
      return `/organizations/${first}`;
    case "access_group":
      return "/access-groups";
    default:
      return undefined;
  }
}

/**
 * Names for ids of one kind, for showing people rather than ids. Kinds listed in full (teams,
 * organizations, projects) are read once; keys and people are read one by one, as many as asked.
 * Anything it cannot name is shown as it is.
 */
export function useNames(kind: string, ids: (string | null | undefined)[]) {
  const { can } = useSession();
  const wanted = [...new Set(ids.filter((x): x is string => !!x))];
  const members = kind === "team_member" || kind === "organization_member";
  const userIds = kind === "user" ? wanted : members ? wanted.map((w) => w.split(":")[1]).filter((x): x is string => !!x) : [];
  const keyIds = kind === "key" ? wanted.filter((w) => UUID.test(w)) : [];
  const teams = useQuery({
    queryKey: ["teams", "all"],
    queryFn: () => data(api.GET("/admin/v1/teams", { params: { query: { limit: "200" } } })),
    enabled: (kind === "team" || kind === "team_member" || kind === "project") && can("teams:read"),
    retry: false,
  });
  const orgs = useQuery({
    queryKey: ["organizations", "all"],
    queryFn: () => data(api.GET("/admin/v1/organizations", { params: { query: { limit: "200" } } })),
    enabled: (kind === "organization" || kind === "organization_member") && can("organizations:read"),
    retry: false,
  });
  const projects = useQuery({
    queryKey: ["projects", "all"],
    queryFn: () => data(api.GET("/admin/v1/projects", { params: { query: { limit: "200" } } })),
    enabled: kind === "project" && can("projects:read"),
    retry: false,
  });
  const groups = useQuery({
    queryKey: ["access-groups", "all"],
    queryFn: () => data(api.GET("/admin/v1/access_groups", { params: { query: { limit: "200" } } })),
    enabled: kind === "access_group" && wanted.some((w) => UUID.test(w)),
    retry: false,
  });
  const keys = useQueries({
    queries: keyIds.slice(0, 100).map((id) => ({
      queryKey: ["key", id],
      queryFn: () => data(api.GET("/admin/v1/keys/{id}", { params: { path: { id } } })),
      retry: false,
      staleTime: 60_000,
    })),
  });
  const users = useQueries({
    queries: [...new Set(userIds)].slice(0, 100).map((id) => ({
      queryKey: ["user", id],
      queryFn: () => data(api.GET("/admin/v1/users/{id}", { params: { path: { id } } })),
      retry: false,
      staleTime: 60_000,
    })),
  });

  const names = new Map<string, string>();
  for (const t of teams.data?.data ?? []) names.set(`team:${t.id}`, t.name);
  for (const o of orgs.data?.data ?? []) names.set(`organization:${o.id}`, o.name);
  for (const p of projects.data?.data ?? []) names.set(`project:${p.id}`, p.name);
  for (const g of groups.data?.data ?? []) names.set(`access_group:${g.id}`, g.name);
  for (const k of keys) if (k.data) names.set(`key:${k.data.id}`, displayName(k.data));
  for (const u of users) if (u.data) names.set(`user:${u.data.id}`, u.data.name || u.data.email);

  return (id: string | null | undefined): string => {
    if (!id) return "—";
    if (members) {
      const [scope, user] = id.split(":");
      const where = names.get(`${kind === "team_member" ? "team" : "organization"}:${scope}`) ?? "—";
      return `${names.get(`user:${user}`) ?? user} in ${where}`;
    }
    return names.get(`${kind}:${id}`) ?? id;
  };
}
