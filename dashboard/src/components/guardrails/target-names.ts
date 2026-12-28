"use client";

import { useNames } from "@/lib/entities";
import { TARGET_LABEL } from "@/lib/policies";

/** Names for what guardrails and policies are attached to, where the dashboard can find them. */
export function useTargetNames(rows: { target_type?: string | null; target_id?: string | null }[]) {
  const of = (kind: string) => rows.filter((r) => r.target_type === kind).map((r) => r.target_id ?? "");
  const key = useNames("key", of("key"));
  const team = useNames("team", of("team"));
  const project = useNames("project", of("project"));
  const organization = useNames("organization", of("organization"));
  const named: Record<string, (id: string) => string> = { key, team, project, organization };
  const name = (type: string, id: string) => named[type]?.(id) ?? id;
  return {
    name,
    /** Such as "Team Research", or "Every request". */
    label(type: string, id: string): string {
      return type === "instance" ? (TARGET_LABEL.instance ?? "Every request") : `${TARGET_LABEL[type] ?? type} ${name(type, id)}`;
    },
  };
}

/** Where an attachment's target has a page of its own. */
export function targetHref(type: string, id: string): string | undefined {
  switch (type) {
    case "key":
      return `/keys/${id}`;
    case "team":
      return `/teams/${id}`;
    case "organization":
      return `/organizations/${id}`;
    default:
      return undefined;
  }
}
