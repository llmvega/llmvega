"use client";

import { useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { Field } from "@/components/forms/field";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { displayName } from "@/components/keys/status";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { ENTITY_LABEL, ENTITY_TYPES, type EntityType } from "@/lib/entities";

/** What a budget or a limit is about, as the API names it. */
export interface Entity {
  entity_type: EntityType;
  entity_id: string;
  /** For a customer: the organization whose keys name it. */
  organization_id?: string | null;
}

function useList(what: "teams" | "organizations" | "projects", enabled: boolean) {
  return useQuery({
    queryKey: [what, "all"],
    queryFn: async (): Promise<{ data: { id: string; name: string }[] }> => {
      const query = { params: { query: { limit: "200" } } };
      if (what === "teams") return data(api.GET("/admin/v1/teams", query));
      if (what === "organizations") return data(api.GET("/admin/v1/organizations", query));
      return data(api.GET("/admin/v1/projects", query));
    },
    enabled,
  });
}

function Choose({ id, label, value, onChange, options, placeholder }: { id: string; label: string; value: string; onChange: (v: string) => void; options: { id: string; name: string }[]; placeholder?: string }) {
  return (
    <Field id={id} label={label}>
      <Select value={value} onValueChange={onChange}>
        <SelectTrigger id={id}>
          <SelectValue placeholder={placeholder ?? "Choose"} />
        </SelectTrigger>
        <SelectContent>
          {options.map((o) => (
            <SelectItem key={o.id} value={o.id}>
              {o.name}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
    </Field>
  );
}

/** Finds a person by name or email. */
export function PersonSearch({ id, value, onChange }: { id: string; value: string; onChange: (v: string) => void }) {
  const [q, setQ] = useState("");
  const users = useQuery({
    queryKey: ["users", "search", q],
    queryFn: () => data(api.GET("/admin/v1/users", { params: { query: { q, limit: "20" } } })),
    enabled: q.trim().length > 1,
  });
  return (
    <div className="grid gap-2">
      <Field id={`${id}-q`} label="Person" hint="Type part of their name or email.">
        <Input id={`${id}-q`} aria-describedby={`${id}-q-hint`} value={q} onChange={(e) => setQ(e.target.value)} autoComplete="off" />
      </Field>
      {(users.data?.data.length ?? 0) > 0 && (
        <Choose id={id} label="Which one" value={value} onChange={onChange} options={users.data!.data.map((u) => ({ id: u.id, name: u.name ? `${u.name} · ${u.email}` : u.email }))} />
      )}
    </div>
  );
}

/**
 * Chooses something to limit: a key, a person, a team, a member of one, a project, an organization,
 * a member of one, a customer or a tag; for budgets, also a provider, a deployment or an access group. `onChange` gets nothing until the choice is complete.
 */
export function EntityPicker({
  value,
  onChange,
  types = ENTITY_TYPES,
  hideType = false,
  idPrefix = "e",
}: {
  value: Entity | null;
  onChange: (e: Entity | null) => void;
  types?: readonly EntityType[];
  /** Leaves out the choice of kind, when the kind was chosen elsewhere. */
  hideType?: boolean;
  /** Keeps element ids apart when a page has more than one picker. */
  idPrefix?: string;
}) {
  const { can } = useSession();
  const [type, setType] = useState<EntityType>(value?.entity_type ?? types[0] ?? "key");
  const [first, setFirst] = useState(value?.entity_id.split(":")[0] ?? "");
  const [second, setSecond] = useState(value?.entity_id.split(":")[1] ?? "");
  const [org, setOrg] = useState(value?.organization_id ?? "");
  const teams = useList("teams", (type === "team" || type === "team_member") && can("teams:read"));
  const orgs = useList("organizations", (type === "organization" || type === "organization_member" || type === "customer") && can("organizations:read"));
  const projects = useList("projects", type === "project" && can("projects:read"));
  const providers = useQuery({
    queryKey: ["providers"],
    queryFn: () => data(api.GET("/admin/v1/providers")),
    enabled: type === "provider",
  });
  const deployments = useQuery({
    queryKey: ["deployments-health"],
    queryFn: () => data(api.GET("/admin/v1/deployments/health")),
    enabled: type === "deployment" && can("models:read"),
  });
  const groups = useQuery({
    queryKey: ["access-groups", "all"],
    queryFn: () => data(api.GET("/admin/v1/access_groups", { params: { query: { limit: "200" } } })),
    enabled: type === "access_group" && can("access_groups:read"),
  });
  const fileGroups = useQuery({
    queryKey: ["config-access-groups"],
    queryFn: () => data(api.GET("/admin/v1/model_access_groups")),
    enabled: type === "access_group" && can("models:read"),
    retry: false,
  });
  const keys = useQuery({
    queryKey: ["keys", "picker"],
    queryFn: () => data(api.GET("/admin/v1/keys", { params: { query: { limit: "200", sort: "created_at", order: "desc" } } })),
    enabled: type === "key",
  });

  function update(next: { type?: EntityType; first?: string; second?: string; org?: string }) {
    const t = next.type ?? type;
    const a = next.first ?? first;
    const b = next.second ?? second;
    const o = next.org ?? org;
    const members = t === "team_member" || t === "organization_member";
    const complete = a.trim() !== "" && (!members || b !== "");
    onChange(complete ? { entity_type: t, entity_id: members ? `${a}:${b}` : a.trim(), organization_id: t === "customer" ? o || null : undefined } : null);
  }

  return (
    <div className="grid gap-3">
      {!hideType && (
      <Field id={`${idPrefix}-type`} label="Applies to">
        <Select
          value={type}
          onValueChange={(v) => {
            setType(v as EntityType);
            setFirst("");
            setSecond("");
            update({ type: v as EntityType, first: "", second: "" });
          }}
        >
          <SelectTrigger id={`${idPrefix}-type`}>
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {types.map((t) => (
              <SelectItem key={t} value={t}>
                {ENTITY_LABEL[t]}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </Field>
      )}
      {type === "key" && (
        <Choose
          id={`${idPrefix}-key`}
          label="Key"
          value={first}
          onChange={(v) => {
            setFirst(v);
            update({ first: v });
          }}
          options={(keys.data?.data ?? []).map((k) => ({ id: k.id, name: displayName(k) }))}
        />
      )}
      {type === "user" && (
        <PersonSearch
          id={`${idPrefix}-user`}
          value={first}
          onChange={(v) => {
            setFirst(v);
            update({ first: v });
          }}
        />
      )}
      {(type === "team" || type === "team_member") && (
        <Choose
          id={`${idPrefix}-team`}
          label="Team"
          value={first}
          onChange={(v) => {
            setFirst(v);
            update({ first: v });
          }}
          options={teams.data?.data ?? []}
        />
      )}
      {(type === "organization" || type === "organization_member") && (
        <Choose
          id={`${idPrefix}-org`}
          label="Organization"
          value={first}
          onChange={(v) => {
            setFirst(v);
            update({ first: v });
          }}
          options={orgs.data?.data ?? []}
        />
      )}
      {(type === "team_member" || type === "organization_member") && (
        <PersonSearch
          id={`${idPrefix}-member`}
          value={second}
          onChange={(v) => {
            setSecond(v);
            update({ second: v });
          }}
        />
      )}
      {type === "project" && (
        <Choose
          id={`${idPrefix}-project`}
          label="Project"
          value={first}
          onChange={(v) => {
            setFirst(v);
            update({ first: v });
          }}
          options={projects.data?.data ?? []}
        />
      )}
      {type === "provider" && (
        <Choose
          id={`${idPrefix}-provider`}
          label="Provider"
          value={first}
          onChange={(v) => {
            setFirst(v);
            update({ first: v });
          }}
          options={(providers.data?.data ?? []).map((p) => ({ id: p.id, name: p.id })).sort((a, b) => a.name.localeCompare(b.name))}
        />
      )}
      {type === "deployment" && (
        <Choose
          id={`${idPrefix}-deployment`}
          label="Deployment"
          value={first}
          onChange={(v) => {
            setFirst(v);
            update({ first: v });
          }}
          options={(deployments.data?.data ?? []).map((d) => ({ id: d.id, name: `${d.model_group} · ${d.provider} · ${d.id}` }))}
        />
      )}
      {type === "access_group" && (
        <Choose
          id={`${idPrefix}-group`}
          label="Access group"
          value={first}
          onChange={(v) => {
            setFirst(v);
            update({ first: v });
          }}
          options={[
            ...(groups.data?.data ?? []).map((g) => ({ id: g.id, name: g.name })),
            ...(fileGroups.data?.data ?? []).map((g) => ({ id: g.name, name: `${g.name} (from the configuration)` })),
          ]}
        />
      )}
      {(type === "customer" || type === "tag") && (
        <Field id={`${idPrefix}-name`} label={type === "customer" ? "Customer ID" : "Tag"} hint={type === "customer" ? "As requests name it in `user`." : "As requests send it in `metadata.tags`."}>
          <Input
            id={`${idPrefix}-name`}
            aria-describedby={`${idPrefix}-name-hint`}
            value={first}
            onChange={(e) => {
              setFirst(e.target.value);
              update({ first: e.target.value });
            }}
          />
        </Field>
      )}
      {type === "customer" && (orgs.data?.data.length ?? 0) > 0 && (
        <Choose
          id={`${idPrefix}-cust-org`}
          label="Named by keys of"
          value={org || "none"}
          onChange={(v) => {
            const o = v === "none" ? "" : v;
            setOrg(o);
            update({ org: o });
          }}
          options={[{ id: "none", name: "No organization" }, ...(orgs.data?.data ?? [])]}
        />
      )}
    </div>
  );
}
