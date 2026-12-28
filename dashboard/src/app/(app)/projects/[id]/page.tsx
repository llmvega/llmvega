"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowLeftIcon, BanIcon, CircleCheckIcon, PencilIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useParams, useRouter } from "next/navigation";
import { useState } from "react";
import { useConfirm } from "@/components/confirm";
import { KeysCard } from "@/components/keys/keys-card";
import { EntityGuardrails } from "@/components/guardrails/entity-guardrails";
import { EntityLimits } from "@/components/limits/entity-limits";
import { ProjectForm } from "@/components/projects/project-form";
import { RelatedLinks } from "@/components/related-links";
import { ErrorState } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Skeleton } from "@/components/ui/skeleton";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { dateTime } from "@/lib/format";

export default function ProjectPage() {
  const { id } = useParams<{ id: string }>();
  const { can, canAt } = useSession();
  const router = useRouter();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [editing, setEditing] = useState(false);
  const project = useQuery({ queryKey: ["projects", "one", id], queryFn: () => data(api.GET("/admin/v1/projects/{id}", { params: { path: { id } } })) });
  const teamId = project.data?.team_id;
  const team = useQuery({
    queryKey: ["teams", "one", teamId],
    queryFn: () => data(api.GET("/admin/v1/teams/{id}", { params: { path: { id: teamId! } } })),
    enabled: !!teamId && can("teams:read"),
  });

  if (project.error) return <ErrorState error={project.error} retry={() => project.refetch()} />;
  if (!project.data) return <Skeleton className="h-64" />;
  const p = project.data;
  const t = team.data;
  const org = t?.organization_id;
  const write = canAt("projects:write", { type: "project", id: p.id, team: p.team_id, org });
  // Its models and blocked flag are its ceiling, set from its team.
  const ceiling = canAt("projects:write", { type: "team", id: p.team_id, org });
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["projects"] });

  return (
    <div className="space-y-6">
      <Link href="/projects" className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
        <ArrowLeftIcon className="size-4" /> Projects
      </Link>
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="space-y-1">
          <h1 className="flex items-center gap-2 text-2xl font-semibold tracking-tight">
            {p.name} {p.blocked && <Badge variant="destructive">Blocked</Badge>}
          </h1>
          <p className="text-sm text-muted-foreground">
            In{" "}
            {t ? (
              <Link href={`/teams/${t.id}`} className="underline-offset-4 hover:underline">
                {t.name}
              </Link>
            ) : (
              "a team"
            )}{" "}
            · created {dateTime(p.created_at)}
          </p>
          <RelatedLinks requests={`project_id=${p.id}`} usage={`project=${p.id}`} audit={{ href: `object_type=project&object_id=${p.id}`, label: "Its history" }} />
        </div>
        <div className="flex flex-wrap gap-2">
          {write && (
            <Button variant="outline" onClick={() => setEditing(true)}>
              <PencilIcon /> Edit
            </Button>
          )}
          {ceiling && (
            <Button
              variant="outline"
              onClick={() =>
                confirm({
                  title: p.blocked ? `Unblock ${p.name}?` : `Block ${p.name}?`,
                  body: p.blocked ? "Its keys work again." : "Every request through its keys is refused until it is unblocked.",
                  confirm: p.blocked ? "Unblock" : "Block",
                  done: p.blocked ? "Unblocked" : "Blocked",
                  action: async () => {
                    await data(api.PATCH("/admin/v1/projects/{id}", { params: { path: { id: p.id } }, body: { blocked: !p.blocked } }));
                    refresh();
                  },
                })
              }
            >
              {p.blocked ? <CircleCheckIcon /> : <BanIcon />} {p.blocked ? "Unblock" : "Block"}
            </Button>
          )}
          {ceiling && (
            <Button
              variant="destructive"
              onClick={() =>
                confirm({
                  title: `Delete ${p.name}?`,
                  body: "Only a project without keys can be deleted. This cannot be undone.",
                  confirm: "Delete",
                  destructive: true,
                  done: "Deleted",
                  action: async () => {
                    await data(api.DELETE("/admin/v1/projects/{id}", { params: { path: { id: p.id } } }));
                    await refresh();
                    router.push("/projects");
                  },
                })
              }
            >
              <Trash2Icon /> Delete
            </Button>
          )}
        </div>
      </div>

      <Card>
        <CardHeader>
          <CardTitle>About it</CardTitle>
          <CardDescription>What its keys may use, within its team&apos;s models.</CardDescription>
        </CardHeader>
        <CardContent className="grid gap-3 text-sm">
          <div>
            <div className="text-muted-foreground">Description</div>
            <div data-testid="project-description">{p.description || "None"}</div>
          </div>
          <div>
            <div className="text-muted-foreground">Models</div>
            <div data-testid="project-models">{p.models.length ? p.models.join(", ") : "Every model its team allows"}</div>
          </div>
        </CardContent>
      </Card>
      <EntityLimits entity={{ entity_type: "project", entity_id: p.id }} what="this project" />
      <EntityGuardrails type="project" id={p.id} what="this project" />
      <KeysCard owner={{ project_id: p.id }} description="Keys whose spend and limits count toward this project." empty="Create one under Keys and choose this project." />

      <Dialog open={editing} onOpenChange={setEditing}>
        {editing && (
          <DialogContent>
            <DialogHeader>
              <DialogTitle>Edit {p.name}</DialogTitle>
              <DialogDescription>Its team stays the same.</DialogDescription>
            </DialogHeader>
            <ProjectForm
              teams={t ? [t] : []}
              current={p}
              onDone={() => {
                setEditing(false);
                refresh();
              }}
            />
          </DialogContent>
        )}
      </Dialog>
      {dialog}
    </div>
  );
}
