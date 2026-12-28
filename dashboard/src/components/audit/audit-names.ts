"use client";

import { useNames } from "@/lib/entities";
import { actorOf, OBJECT_TYPES, snapshotName, type AuditEntry } from "@/lib/audit";

const NAMED = ["key", "user", "team", "organization", "project"] as const;

/** Names for who made each change and what each was about, where the dashboard can find them. */
export function useAuditNames(entries: Pick<AuditEntry, "actor_type" | "actor_id" | "object_type" | "object_id">[]) {
  const of = (kind: string) => [
    ...entries.filter((e) => e.object_type === kind).map((e) => e.object_id),
    ...entries.filter((e) => actorOf(e).kind === kind).map((e) => e.actor_id),
  ];
  const key = useNames("key", of("key"));
  const user = useNames("user", of("user"));
  const team = useNames("team", of("team"));
  const organization = useNames("organization", of("organization"));
  const project = useNames("project", of("project"));
  const names: Record<(typeof NAMED)[number], (id: string) => string> = { key, user, team, organization, project };

  return {
    actor(e: Pick<AuditEntry, "actor_type" | "actor_id">): string {
      const a = actorOf(e);
      if (a.kind === "master") return "The master key";
      if (a.kind === "user") return names.user(a.id);
      if (a.kind === "key") return `Key ${names.key(a.id)}`;
      return a.id || "—";
    },
    /** Named by its page's lookup where it has one, else by what the entry recorded of it. */
    object(e: Pick<AuditEntry, "object_type" | "object_id"> & Partial<Pick<AuditEntry, "before" | "after">>): string {
      const named = (NAMED as readonly string[]).includes(e.object_type)
        ? names[e.object_type as (typeof NAMED)[number]](e.object_id)
        : (snapshotName(e.object_type, e.before, e.after) ?? e.object_id);
      return `${OBJECT_TYPES[e.object_type] ?? e.object_type} ${named}`;
    },
  };
}
