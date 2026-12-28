"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PlusIcon, Trash2Icon, XIcon } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { described, Field } from "@/components/forms/field";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession, type Scope } from "@/lib/api/session";
import { dateTime } from "@/lib/format";
import { useOrganizations } from "@/lib/organizations";
import { PROMPT_ROLES, promptProblems, SHARED, variablesOf, versionBody, type PromptForm } from "@/lib/tools";

type Prompt = Schemas["PromptView"];
type Version = Schemas["VersionView"];

function useTeams(enabled: boolean) {
  return useQuery({
    queryKey: ["teams", "all"],
    queryFn: () => data(api.GET("/admin/v1/teams", { params: { query: { limit: "200" } } })),
    enabled,
  });
}

function scopeOf(p: Prompt): Scope {
  if (p.team_id) return { type: "team", id: p.team_id, org: p.organization_id };
  if (p.organization_id) return { type: "organization", id: p.organization_id };
  return { type: "instance" };
}

/** Where a prompt is addressed: its id once stored, its name in the configuration file. */
const ref = (p: Prompt) => p.id ?? p.name;

export default function PromptsPage() {
  const { can, canAt } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [adding, setAdding] = useState(false);
  const [open, setOpen] = useState<string | null>(null);
  const orgs = useOrganizations(can("organizations:read"));
  const teams = useTeams(can("teams:read"));
  const prompts = useQuery({ queryKey: ["prompts"], queryFn: () => data(api.GET("/admin/v1/prompts")) });
  const rows = prompts.data?.data ?? [];
  const writable = (p: Prompt) => p.source === "runtime" && canAt("prompts:write", scopeOf(p));
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["prompts"] });
  const opened = rows.find((p) => ref(p) === open);
  const owner = (p: Prompt) =>
    p.team_id ? `Team ${teams.data?.data.find((t) => t.id === p.team_id)?.name ?? ""}`.trim() : p.organization_id ? (orgs.data?.data.find((o) => o.id === p.organization_id)?.name ?? "An organization") : null;

  return (
    <div className="space-y-6">
      <PageHeader
        title="Prompts"
        description="Templates requests name with prompt_id, filled with prompt_variables. Each change is a new version; requests get the live one unless they ask for another."
        actions={
          can("prompts:write") && (
            <Button onClick={() => setAdding(true)}>
              <PlusIcon /> Add a prompt
            </Button>
          )
        }
      />
      {prompts.error ? (
        <ErrorState error={prompts.error} retry={() => prompts.refetch()} />
      ) : prompts.isPending ? (
        <Skeleton className="h-48" />
      ) : rows.length === 0 ? (
        <EmptyState title="No prompts">Add one here, or name them under prompts in the configuration file.</EmptyState>
      ) : (
        <div className="rounded-lg border">
          <Table aria-label="Prompts">
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>Belongs to</TableHead>
                <TableHead>Live version</TableHead>
                <TableHead>Changed</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((p) => (
                <TableRow key={ref(p)} data-testid={`prompt-${p.name}`}>
                  <TableCell>
                    <div className="flex items-center gap-2 font-medium">
                      {p.name}
                      {p.source === "file" && <Badge variant="outline">Configuration file</Badge>}
                    </div>
                    {p.description && <div className="max-w-64 truncate text-xs text-muted-foreground">{p.description}</div>}
                  </TableCell>
                  <TableCell>{owner(p) ?? <Badge variant="outline">Shared</Badge>}</TableCell>
                  <TableCell>
                    {p.live_version ? `${p.live_version}` : "None"}
                    {p.latest_version > (p.live_version ?? 0) && <span className="text-xs text-muted-foreground"> (newest {p.latest_version})</span>}
                  </TableCell>
                  <TableCell className="text-sm text-muted-foreground">{p.updated_at ? dateTime(p.updated_at) : "—"}</TableCell>
                  <TableCell className="text-right">
                    <div className="flex justify-end gap-1">
                      <Button variant="outline" size="sm" aria-label={`Open ${p.name}`} onClick={() => setOpen(open === ref(p) ? null : ref(p))}>
                        {open === ref(p) ? "Close" : "Versions"}
                      </Button>
                      {writable(p) && (
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Delete ${p.name}`}
                          onClick={() =>
                            confirm({
                              title: `Delete ${p.name}?`,
                              body: "Every version goes with it. Requests that name it fail from now on.",
                              confirm: "Delete",
                              destructive: true,
                              done: "Prompt deleted",
                              action: async () => {
                                await data(api.DELETE("/admin/v1/prompts/{id}", { params: { path: { id: ref(p) } } }));
                                if (open === ref(p)) setOpen(null);
                                await refresh();
                              },
                            })
                          }
                        >
                          <Trash2Icon />
                        </Button>
                      )}
                    </div>
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}

      {opened && <PromptDetail key={ref(opened)} prompt={opened} canWrite={writable(opened)} onClose={() => setOpen(null)} onChanged={refresh} />}

      <Dialog open={adding} onOpenChange={setAdding}>
        <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-2xl">
          <DialogHeader>
            <DialogTitle>Add a prompt</DialogTitle>
            <DialogDescription>Write {"{{name}}"} where a variable goes. The first version is live at once unless you say otherwise.</DialogDescription>
          </DialogHeader>
          {adding && (
            <PromptFormBody
              onSaved={() => {
                setAdding(false);
                void refresh();
              }}
            />
          )}
        </DialogContent>
      </Dialog>
      {dialog}
    </div>
  );
}

function MessagesEditor({ value, onChange, error }: { value: PromptForm["messages"]; onChange: (v: PromptForm["messages"]) => void; error?: string }) {
  const set = (i: number, part: "role" | "content", v: string) => onChange(value.map((m, j) => (j === i ? { ...m, [part]: v } : m)));
  return (
    <fieldset className="grid gap-3">
      <legend className="mb-1 text-sm font-medium">Messages</legend>
      {value.map((m, i) => (
        <div key={i} className="grid gap-2 rounded-md border p-3">
          <div className="flex items-center justify-between gap-2">
            <Select value={m.role} onValueChange={(v) => set(i, "role", v)}>
              <SelectTrigger aria-label={`Message ${i + 1} role`} className="w-40">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {PROMPT_ROLES.map((r) => (
                  <SelectItem key={r} value={r}>
                    {r}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
            <Button type="button" variant="ghost" size="icon" aria-label={`Remove message ${i + 1}`} onClick={() => onChange(value.filter((_, j) => j !== i))}>
              <XIcon />
            </Button>
          </div>
          <Textarea aria-label={`Message ${i + 1}`} rows={3} value={m.content} onChange={(e) => set(i, "content", e.target.value)} />
        </div>
      ))}
      <div>
        <Button type="button" variant="outline" size="sm" onClick={() => onChange([...value, { role: value.length === 0 ? "system" : "user", content: "" }])}>
          <PlusIcon /> Add a message
        </Button>
      </div>
      {error && (
        <p role="alert" className="text-xs text-destructive">
          {error}
        </p>
      )}
    </fieldset>
  );
}

function VersionFields({ f, set, errors }: { f: PromptForm; set: <K extends keyof PromptForm>(k: K, v: PromptForm[K]) => void; errors: Partial<Record<keyof PromptForm, string>> }) {
  const { variables } = variablesOf(f.messages);
  return (
    <>
      <MessagesEditor value={f.messages} onChange={(v) => set("messages", v)} error={errors.messages} />
      <p className="text-xs text-muted-foreground" data-testid="prompt-variables">
        Variables: {variables.length > 0 ? variables.join(", ") : "none"}
      </p>
      <Field id="p-model" label="Model" hint="Optional: used when a request names none.">
        <Input {...described("p-model", undefined, true)} value={f.model} autoComplete="off" onChange={(e) => set("model", e.target.value)} />
      </Field>
      <Field id="p-params" label="Parameters (JSON)" hint='Optional defaults, such as {"temperature": 0.2}; what a request sets wins.' error={errors.parameters}>
        <Textarea {...described("p-params", errors.parameters, true)} className="font-mono" rows={2} value={f.parameters} onChange={(e) => set("parameters", e.target.value)} />
      </Field>
      <Field id="p-note" label="What changed" hint="Optional, for whoever reads the versions later.">
        <Input {...described("p-note", undefined, true)} value={f.note} onChange={(e) => set("note", e.target.value)} />
      </Field>
      <div className="flex items-center gap-2">
        <Checkbox id="p-live" checked={f.live} onCheckedChange={(v) => set("live", v === true)} />
        <Label htmlFor="p-live" className="font-normal">
          Make this version live now
        </Label>
      </div>
    </>
  );
}

function PromptFormBody({ onSaved }: { onSaved: () => void }) {
  const { can, canAt } = useSession();
  const shared = canAt("prompts:write", { type: "instance" });
  const orgs = useOrganizations(can("organizations:read"));
  const teams = useTeams(can("teams:read"));
  const [f, setF] = useState<PromptForm>({ name: "", description: "", owner: shared ? SHARED : "", messages: [{ role: "system", content: "" }], model: "", parameters: "", note: "", live: true });
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const errors = tried ? promptProblems(f, true) : {};
  const set = <K extends keyof PromptForm>(k: K, v: PromptForm[K]) => setF((x) => ({ ...x, [k]: v }));

  async function save() {
    setTried(true);
    if (Object.keys(promptProblems(f, true)).length > 0) return;
    setBusy(true);
    try {
      const [kind, id] = f.owner.split(":");
      const description = f.description.trim();
      await data(
        api.POST("/admin/v1/prompts", {
          body: {
            name: f.name.trim(),
            ...(description ? { description } : {}),
            ...(kind === "org" ? { organization_id: id } : kind === "team" ? { team_id: id } : {}),
            ...versionBody(f),
          } as never,
        }),
      );
      toast.success("Prompt added");
      onSaved();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not add the prompt");
    } finally {
      setBusy(false);
    }
  }

  return (
    <form
      className="grid gap-4"
      noValidate
      onSubmit={(e) => {
        e.preventDefault();
        void save();
      }}
    >
      <Field id="p-name" label="Name" hint="What requests send as prompt_id." error={errors.name}>
        <Input {...described("p-name", errors.name, true)} value={f.name} autoComplete="off" onChange={(e) => set("name", e.target.value)} />
      </Field>
      <Field id="p-description" label="Description" hint="Optional.">
        <Input {...described("p-description", undefined, true)} value={f.description} onChange={(e) => set("description", e.target.value)} />
      </Field>
      <Field id="p-owner" label="Belongs to" hint="A team's prompt is found before its organization's and shared ones of the same name." error={errors.owner}>
        <Select value={f.owner} onValueChange={(v) => set("owner", v)}>
          <SelectTrigger id="p-owner" aria-invalid={!!errors.owner}>
            <SelectValue placeholder="Choose" />
          </SelectTrigger>
          <SelectContent>
            {shared && <SelectItem value={SHARED}>Shared by everyone</SelectItem>}
            {(orgs.data?.data ?? [])
              .filter((o) => canAt("prompts:write", { type: "organization", id: o.id }))
              .map((o) => (
                <SelectItem key={o.id} value={`org:${o.id}`}>
                  {o.name}
                </SelectItem>
              ))}
            {(teams.data?.data ?? [])
              .filter((t) => canAt("prompts:write", { type: "team", id: t.id, org: t.organization_id }))
              .map((t) => (
                <SelectItem key={t.id} value={`team:${t.id}`}>
                  Team {t.name}
                </SelectItem>
              ))}
          </SelectContent>
        </Select>
      </Field>
      <VersionFields f={f} set={set} errors={errors} />
      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />} Add prompt
        </Button>
      </div>
    </form>
  );
}

function PromptDetail({ prompt, canWrite, onClose, onChanged }: { prompt: Prompt; canWrite: boolean; onClose: () => void; onChanged: () => void }) {
  const queryClient = useQueryClient();
  const [adding, setAdding] = useState(false);
  const key = ["prompt-versions", ref(prompt)];
  const versions = useQuery({
    queryKey: key,
    queryFn: () => data(api.GET("/admin/v1/prompts/{id}/versions", { params: { path: { id: ref(prompt) } } })),
  });
  const rows = [...(versions.data?.data ?? [])].sort((a, b) => b.version - a.version);
  const live = rows.find((v) => v.version === prompt.live_version) ?? rows[0];
  const refresh = async () => {
    await queryClient.invalidateQueries({ queryKey: key });
    onChanged();
  };

  async function makeLive(v: number) {
    try {
      await data(api.POST("/admin/v1/prompts/{id}/live", { params: { path: { id: ref(prompt) } }, body: { version: v } }));
      toast.success(`Version ${v} is live`);
      await refresh();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not make it live");
    }
  }

  return (
    <section aria-label={`${prompt.name}: versions`} className="grid gap-4">
      <div className="flex items-center justify-between">
        <h2 className="text-lg font-semibold">{prompt.name}</h2>
        <div className="flex gap-2">
          {canWrite && !adding && (
            <Button variant="outline" size="sm" onClick={() => setAdding(true)}>
              <PlusIcon /> New version
            </Button>
          )}
          <Button variant="ghost" size="icon" aria-label="Close" onClick={onClose}>
            <XIcon />
          </Button>
        </div>
      </div>
      {adding && live && (
        <Card>
          <CardHeader>
            <CardTitle>New version</CardTitle>
            <CardDescription>Starts from version {live.version}.</CardDescription>
          </CardHeader>
          <CardContent>
            <NewVersion
              prompt={prompt}
              from={live}
              onSaved={async () => {
                setAdding(false);
                await refresh();
              }}
            />
          </CardContent>
        </Card>
      )}
      <Card>
        <CardHeader>
          <CardTitle>Versions</CardTitle>
        </CardHeader>
        <CardContent>
          {versions.error ? (
            <ErrorState error={versions.error} retry={() => versions.refetch()} />
          ) : versions.isPending ? (
            <Skeleton className="h-24" />
          ) : (
            <Table aria-label="Versions">
              <TableHeader>
                <TableRow>
                  <TableHead>Version</TableHead>
                  <TableHead>What changed</TableHead>
                  <TableHead>Variables</TableHead>
                  <TableHead>Made</TableHead>
                  <TableHead>
                    <span className="sr-only">Actions</span>
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {rows.map((v) => (
                  <TableRow key={v.version} data-testid={`version-${v.version}`}>
                    <TableCell>
                      {v.version} {v.version === prompt.live_version && <Badge>Live</Badge>}
                    </TableCell>
                    <TableCell>{v.note ?? <span className="text-muted-foreground">—</span>}</TableCell>
                    <TableCell className="font-mono text-xs">{v.variables.join(", ") || "—"}</TableCell>
                    <TableCell className="text-sm text-muted-foreground">{v.created_at ? `${dateTime(v.created_at)}${v.created_by ? ` by ${v.created_by}` : ""}` : "—"}</TableCell>
                    <TableCell className="text-right">
                      {canWrite && v.version !== prompt.live_version && (
                        <Button variant="outline" size="sm" onClick={() => void makeLive(v.version)}>
                          Make live
                        </Button>
                      )}
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          )}
        </CardContent>
      </Card>
      {live && <Render prompt={prompt} versions={rows} initial={live.version} />}
    </section>
  );
}

function NewVersion({ prompt, from, onSaved }: { prompt: Prompt; from: Version; onSaved: () => void }) {
  const [f, setF] = useState<PromptForm>({
    name: prompt.name,
    description: "",
    owner: SHARED,
    messages: from.messages.map((m) => ({ role: m.role, content: m.content })),
    model: from.model ?? "",
    parameters: Object.keys(from.parameters).length > 0 ? JSON.stringify(from.parameters) : "",
    note: "",
    live: true,
  });
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const errors = tried ? promptProblems(f, false) : {};
  const set = <K extends keyof PromptForm>(k: K, v: PromptForm[K]) => setF((x) => ({ ...x, [k]: v }));

  async function save() {
    setTried(true);
    if (Object.keys(promptProblems(f, false)).length > 0) return;
    setBusy(true);
    try {
      await data(api.POST("/admin/v1/prompts/{id}/versions", { params: { path: { id: ref(prompt) } }, body: versionBody(f) as never }));
      toast.success("Version added");
      onSaved();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not add the version");
    } finally {
      setBusy(false);
    }
  }

  return (
    <form
      className="grid gap-4"
      noValidate
      aria-label="New version"
      onSubmit={(e) => {
        e.preventDefault();
        void save();
      }}
    >
      <VersionFields f={f} set={set} errors={errors} />
      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />} Add version
        </Button>
      </div>
    </form>
  );
}

function Render({ prompt, versions, initial }: { prompt: Prompt; versions: Version[]; initial: number }) {
  const [version, setVersion] = useState(initial);
  const [values, setValues] = useState<Record<string, string>>({});
  const [busy, setBusy] = useState(false);
  const [answer, setAnswer] = useState<Schemas["Rendered"] | null>(null);
  const chosen = versions.find((v) => v.version === version);

  async function run() {
    setBusy(true);
    try {
      const variables = Object.fromEntries((chosen?.variables ?? []).filter((n) => values[n] !== undefined && values[n] !== "").map((n) => [n, values[n]]));
      setAnswer(await data(api.POST("/admin/v1/prompts/{id}/render", { params: { path: { id: ref(prompt) } }, body: { version, variables } })));
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not fill it in");
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle>Fill it in</CardTitle>
        <CardDescription>See what a version&apos;s messages become with some values, without calling a model.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4">
        <form
          className="grid gap-3"
          aria-label="Fill in a version"
          onSubmit={(e) => {
            e.preventDefault();
            void run();
          }}
        >
          <Field id="r-version" label="Version">
            <Select value={String(version)} onValueChange={(v) => setVersion(Number(v))}>
              <SelectTrigger id="r-version" className="w-40">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {versions.map((v) => (
                  <SelectItem key={v.version} value={String(v.version)}>
                    {v.version}
                    {v.version === prompt.live_version ? " (live)" : ""}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </Field>
          {(chosen?.variables ?? []).map((n) => (
            <Field key={n} id={`r-var-${n}`} label={n}>
              <Input id={`r-var-${n}`} value={values[n] ?? ""} onChange={(e) => setValues((x) => ({ ...x, [n]: e.target.value }))} />
            </Field>
          ))}
          <div className="flex justify-end">
            <Button type="submit" disabled={busy}>
              {busy && <LoaderCircleIcon className="animate-spin" />} Fill in
            </Button>
          </div>
        </form>
        {answer && (
          <div role="status" aria-label="Filled in" className="grid gap-2">
            {answer.missing.length > 0 ? (
              <p className="text-sm text-destructive">Missing: {answer.missing.join(", ")}</p>
            ) : (
              (answer.messages ?? []).map((m, i) => (
                <div key={i} className="rounded-md border p-3" data-testid="rendered-message">
                  <div className="text-xs font-medium text-muted-foreground">{m.role}</div>
                  <p className="whitespace-pre-wrap text-sm">{m.content}</p>
                </div>
              ))
            )}
          </div>
        )}
      </CardContent>
    </Card>
  );
}
