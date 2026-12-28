"use client";

import { keepPreviousData, useQuery, useQueryClient } from "@tanstack/react-query";
import { BanIcon, CircleCheckIcon, EllipsisIcon, PencilIcon, PlusIcon, Trash2Icon } from "lucide-react";
import Link from "next/link";
import { useState } from "react";
import { useConfirm } from "@/components/confirm";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { dateTime } from "@/lib/format";
import { ProjectForm } from "@/components/projects/project-form";

type Project = Schemas["Project"];

export default function ProjectsPage() {
  const { can, canAt } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [team, setTeam] = useState("");
  const [cursors, setCursors] = useState<(string | undefined)[]>([undefined]);
  const [editing, setEditing] = useState<Project | "new" | null>(null);
  const cursor = cursors[cursors.length - 1];
  const teams = useQuery({
    queryKey: ["teams", "all"],
    queryFn: () => data(api.GET("/admin/v1/teams", { params: { query: { limit: "200" } } })),
    enabled: can("teams:read"),
  });
  const projects = useQuery({
    queryKey: ["projects", "list", team, cursor],
    queryFn: () => data(api.GET("/admin/v1/projects", { params: { query: { limit: "50", ...(team ? { team_id: team } : {}), ...(cursor ? { cursor } : {}) } } })),
    placeholderData: keepPreviousData,
  });
  const teamList = teams.data?.data ?? [];
  const teamOf = (id: string) => teamList.find((t) => t.id === id);
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["projects"] });
  // Projects are made within a team: anyone who may in some team sees the button.
  const create = can("projects:write") && teamList.length > 0;

  return (
    <>
      <PageHeader
        title="Projects"
        description="Pieces of a team's work, each with its own keys, models and spend."
        actions={
          create && (
            <Button onClick={() => setEditing("new")}>
              <PlusIcon /> Create a project
            </Button>
          )
        }
      />
      {teamList.length > 0 && (
        <Select
          value={team || "all"}
          onValueChange={(v) => {
            setTeam(v === "all" ? "" : v);
            setCursors([undefined]);
          }}
        >
          <SelectTrigger className="w-64" aria-label="Team">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">Every team</SelectItem>
            {teamList.map((t) => (
              <SelectItem key={t.id} value={t.id}>
                {t.name}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      )}
      {projects.error ? (
        <ErrorState error={projects.error} retry={() => projects.refetch()} />
      ) : projects.isPending ? (
        <Skeleton className="h-60" />
      ) : projects.data.data.length === 0 ? (
        <EmptyState title="No projects yet" action={create && <Button onClick={() => setEditing("new")}><PlusIcon /> Create a project</Button>}>
          A project separates one piece of a team&apos;s work: its own keys, models and spend.
        </EmptyState>
      ) : (
        <>
          <div className="rounded-lg border">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Name</TableHead>
                  <TableHead>Team</TableHead>
                  <TableHead>Models</TableHead>
                  <TableHead>Status</TableHead>
                  <TableHead>Created</TableHead>
                  <TableHead>
                    <span className="sr-only">Actions</span>
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {projects.data.data.map((p) => {
                  const t = teamOf(p.team_id);
                  const at = { type: "project", id: p.id, team: p.team_id, org: t?.organization_id } as const;
                  const write = canAt("projects:write", at);
                  // Its models and blocked flag are its ceiling, set from its team.
                  const ceiling = canAt("projects:write", { type: "team", id: p.team_id, org: t?.organization_id });
                  return (
                    <TableRow key={p.id} data-testid={`project-${p.name}`}>
                      <TableCell>
                        <Link href={`/projects/${p.id}`} className="font-medium underline-offset-4 hover:underline">
                          {p.name}
                        </Link>
                        {p.description && <p className="max-w-80 truncate text-xs text-muted-foreground">{p.description}</p>}
                      </TableCell>
                      <TableCell>
                        {t ? (
                          <Link href={`/teams/${t.id}`} className="underline-offset-4 hover:underline">
                            {t.name}
                          </Link>
                        ) : (
                          <span className="text-muted-foreground">—</span>
                        )}
                      </TableCell>
                      <TableCell className="max-w-64 truncate text-muted-foreground">{p.models.length ? p.models.join(", ") : "Its team's"}</TableCell>
                      <TableCell>{p.blocked ? <Badge variant="destructive">Blocked</Badge> : <Badge variant="success">Active</Badge>}</TableCell>
                      <TableCell className="text-muted-foreground">{dateTime(p.created_at)}</TableCell>
                      <TableCell className="text-right">
                        {write && (
                          <DropdownMenu>
                            <DropdownMenuTrigger asChild>
                              <Button variant="ghost" size="icon" aria-label={`Actions for ${p.name}`}>
                                <EllipsisIcon />
                              </Button>
                            </DropdownMenuTrigger>
                            <DropdownMenuContent align="end">
                              <DropdownMenuItem onSelect={() => setEditing(p)}>
                                <PencilIcon /> Edit
                              </DropdownMenuItem>
                              {ceiling && (
                                <DropdownMenuItem
                                  onSelect={() =>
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
                                </DropdownMenuItem>
                              )}
                              {ceiling && (
                                <>
                                  <DropdownMenuSeparator />
                                  <DropdownMenuItem
                                    variant="destructive"
                                    onSelect={() =>
                                      confirm({
                                        title: `Delete ${p.name}?`,
                                        body: "Only a project without keys can be deleted. This cannot be undone.",
                                        confirm: "Delete",
                                        destructive: true,
                                        done: "Deleted",
                                        action: async () => {
                                          await data(api.DELETE("/admin/v1/projects/{id}", { params: { path: { id: p.id } } }));
                                          refresh();
                                        },
                                      })
                                    }
                                  >
                                    <Trash2Icon /> Delete
                                  </DropdownMenuItem>
                                </>
                              )}
                            </DropdownMenuContent>
                          </DropdownMenu>
                        )}
                      </TableCell>
                    </TableRow>
                  );
                })}
              </TableBody>
            </Table>
          </div>
          <div className="flex justify-end gap-2">
            <Button variant="outline" size="sm" disabled={cursors.length === 1} onClick={() => setCursors((c) => c.slice(0, -1))}>
              Previous
            </Button>
            <Button variant="outline" size="sm" disabled={!projects.data.has_more} onClick={() => setCursors((c) => [...c, projects.data.next_cursor ?? undefined])}>
              Next
            </Button>
          </div>
        </>
      )}
      <Dialog open={editing !== null} onOpenChange={(open) => !open && setEditing(null)}>
        {editing && (
          <DialogContent>
            <DialogHeader>
              <DialogTitle>{editing === "new" ? "Create a project" : `Edit ${editing.name}`}</DialogTitle>
              <DialogDescription>{editing === "new" ? "Give it keys under Keys, choosing this project." : "Its team stays the same."}</DialogDescription>
            </DialogHeader>
            <ProjectForm
              teams={teamList.filter((t) => canAt("projects:write", { type: "team", id: t.id, org: t.organization_id }))}
              current={editing === "new" ? undefined : editing}
              onDone={() => {
                setEditing(null);
                refresh();
              }}
            />
          </DialogContent>
        )}
      </Dialog>
      {dialog}
    </>
  );
}
