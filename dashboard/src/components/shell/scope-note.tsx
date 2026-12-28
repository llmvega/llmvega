"use client";

import { EyeIcon } from "lucide-react";
import { useSession } from "@/lib/api/session";
import { useNames } from "@/lib/entities";
import { reachOf, reachText } from "@/lib/scope";

/**
 * Says what part of the gateway a page shows this person: their organization's, their team's, or
 * their own. Nothing for those who see all of it. The API already shows no more than that.
 */
export function ScopeNote({ permission, what, own = false }: { permission: string; what: string; own?: boolean }) {
  const { me } = useSession();
  const reach = reachOf(me, permission, own);
  const ids = reach.kind === "scoped" ? reach : { organizations: [], teams: [], projects: [] };
  const org = useNames("organization", ids.organizations);
  const team = useNames("team", ids.teams);
  const project = useNames("project", ids.projects);
  const text = reachText(reach, what, (kind, id) => (kind === "organization" ? org(id) : kind === "team" ? team(id) : project(id)));
  if (!text) return null;
  return (
    <p className="flex items-center gap-2 rounded-md border bg-muted/40 px-3 py-2 text-sm text-muted-foreground" data-testid="scope-note">
      <EyeIcon className="size-4 shrink-0" aria-hidden /> {text}
    </p>
  );
}
