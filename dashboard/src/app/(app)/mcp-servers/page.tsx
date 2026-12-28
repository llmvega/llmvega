"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PencilIcon, PlayIcon, PlusIcon, Trash2Icon, XIcon } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { described, Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Grants } from "@/components/tools/grants";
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
import { useSession } from "@/lib/api/session";
import { useOrganizations } from "@/lib/organizations";
import { jsonObject, serverBody, serverProblems, SHARED, type ServerForm } from "@/lib/tools";

type Server = Schemas["McpServerView"];
interface Tool {
  name: string;
  description?: string | null;
  inputSchema?: unknown;
}

export default function McpServersPage() {
  const { can, canAt } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [editing, setEditing] = useState<Server | "new" | null>(null);
  const [open, setOpen] = useState<string | null>(null);
  const orgs = useOrganizations(can("organizations:read"));
  const orgName = (id?: string | null) => orgs.data?.data.find((o) => o.id === id)?.name ?? "An organization";
  const servers = useQuery({ queryKey: ["mcp-servers"], queryFn: () => data(api.GET("/admin/v1/mcp_servers")) });
  const rows = servers.data?.data ?? [];
  const writable = (s: Server) => canAt("mcp_servers:write", s.organization_id ? { type: "organization", id: s.organization_id } : { type: "instance" });
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["mcp-servers"] });
  const opened = rows.find((s) => s.name === open);

  return (
    <div className="space-y-6">
      <PageHeader
        title="MCP servers"
        description="Tool servers callers reach through the gateway at /mcp, each tool named <server>__<tool>. A server is used by whoever is granted it, or by everyone when it is open to all."
        actions={
          can("mcp_servers:write") && (
            <Button onClick={() => setEditing("new")}>
              <PlusIcon /> Add a server
            </Button>
          )
        }
      />
      {servers.error ? (
        <ErrorState error={servers.error} retry={() => servers.refetch()} />
      ) : servers.isPending ? (
        <Skeleton className="h-48" />
      ) : rows.length === 0 ? (
        <EmptyState title="No MCP servers">Add one here, or name them under mcp_servers in the configuration file.</EmptyState>
      ) : (
        <div className="rounded-lg border">
          <Table aria-label="MCP servers">
            <TableHeader>
              <TableRow>
                <TableHead>Name</TableHead>
                <TableHead>Address</TableHead>
                <TableHead>Belongs to</TableHead>
                <TableHead>Used by</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((s) => (
                <TableRow key={s.name} data-testid={`server-${s.name}`}>
                  <TableCell>
                    <div className="flex items-center gap-2 font-medium">
                      {s.name}
                      {s.source === "file" && <Badge variant="outline">Configuration file</Badge>}
                      {!s.enabled && <Badge variant="secondary">Off</Badge>}
                    </div>
                    {s.description && <div className="max-w-64 truncate text-xs text-muted-foreground">{s.description}</div>}
                  </TableCell>
                  <TableCell className="max-w-72 truncate font-mono text-xs">{s.url ?? (s.transport === "process" ? "A program the gateway runs" : "—")}</TableCell>
                  <TableCell>{s.organization_id ? orgName(s.organization_id) : <Badge variant="outline">Shared</Badge>}</TableCell>
                  <TableCell>{s.available_to_all ? "Everyone" : "Those granted it"}</TableCell>
                  <TableCell className="text-right">
                    <div className="flex justify-end gap-1">
                      <Button variant="outline" size="sm" aria-label={`Open ${s.name}`} onClick={() => setOpen(open === s.name ? null : s.name)}>
                        {open === s.name ? "Close" : "Tools and grants"}
                      </Button>
                      {s.source === "runtime" && writable(s) && (
                        <>
                          <Button variant="ghost" size="icon" aria-label={`Edit ${s.name}`} onClick={() => setEditing(s)}>
                            <PencilIcon />
                          </Button>
                          <Button
                            variant="ghost"
                            size="icon"
                            aria-label={`Delete ${s.name}`}
                            onClick={() =>
                              confirm({
                                title: `Delete ${s.name}?`,
                                body: "Every grant of it goes too, and it leaves the access groups that hold it. Callers lose its tools at once.",
                                confirm: "Delete",
                                destructive: true,
                                done: "Server deleted",
                                action: async () => {
                                  await data(api.DELETE("/admin/v1/mcp_servers/{id}", { params: { path: { id: s.id! } } }));
                                  if (open === s.name) setOpen(null);
                                  await refresh();
                                },
                              })
                            }
                          >
                            <Trash2Icon />
                          </Button>
                        </>
                      )}
                    </div>
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}

      {opened && <ServerDetail key={opened.name} server={opened} canWrite={writable(opened)} onClose={() => setOpen(null)} />}

      <Dialog open={editing !== null} onOpenChange={(v) => !v && setEditing(null)}>
        <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-xl">
          <DialogHeader>
            <DialogTitle>{editing === "new" ? "Add an MCP server" : `Edit ${editing?.name ?? ""}`}</DialogTitle>
            <DialogDescription>Reached over streamable HTTP. Header values are sealed when stored and never shown again.</DialogDescription>
          </DialogHeader>
          {editing !== null && (
            <ServerFormBody
              server={editing === "new" ? undefined : editing}
              onSaved={() => {
                setEditing(null);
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

function ServerDetail({ server, canWrite, onClose }: { server: Server; canWrite: boolean; onClose: () => void }) {
  const tools = useQuery({
    queryKey: ["mcp-tools", server.name],
    queryFn: async () => (await data(api.GET("/admin/v1/mcp_servers/{id}/tools", { params: { path: { id: server.name } } }))) as unknown as { data: Tool[] },
    retry: false,
  });
  const names = (tools.data?.data ?? []).map((t) => t.name);
  return (
    <section aria-label={`${server.name}: tools and grants`} className="grid gap-4">
      <div className="flex items-center justify-between">
        <h2 className="text-lg font-semibold">{server.name}</h2>
        <Button variant="ghost" size="icon" aria-label="Close" onClick={onClose}>
          <XIcon />
        </Button>
      </div>
      <Card>
        <CardHeader>
          <CardTitle>Tools</CardTitle>
          <CardDescription>
            {server.allowed_tools.length > 0 ? `Only ${server.allowed_tools.join(", ")} are offered.` : "Every tool it lists is offered."} Header names sent: {server.header_names.length > 0 ? server.header_names.join(", ") : "none"}.
          </CardDescription>
        </CardHeader>
        <CardContent>
          {tools.error ? (
            <ErrorState error={tools.error} retry={() => tools.refetch()} title="Could not reach the server" />
          ) : tools.isPending ? (
            <Skeleton className="h-24" />
          ) : names.length === 0 ? (
            <p className="text-sm text-muted-foreground">It offers no tools.</p>
          ) : (
            <ul className="grid gap-2" aria-label="Tools">
              {tools.data!.data.map((t) => (
                <li key={t.name} className="rounded-md border p-3" data-testid={`tool-${t.name}`}>
                  <div className="font-mono text-sm">{t.name}</div>
                  {t.description && <p className="text-sm text-muted-foreground">{t.description}</p>}
                </li>
              ))}
            </ul>
          )}
        </CardContent>
      </Card>
      {canWrite && names.length > 0 && <TryTool server={server.name} tools={names} />}
      <Grants objectType="mcp_server" objectId={server.name} canGrant={canWrite} toolSuggestions={names} />
    </section>
  );
}

function TryTool({ server, tools }: { server: string; tools: string[] }) {
  const [tool, setTool] = useState(tools[0] ?? "");
  const [args, setArgs] = useState("{}");
  const [busy, setBusy] = useState(false);
  const [answer, setAnswer] = useState<{ result?: unknown; error?: string; ms: number } | null>(null);
  const parsed = jsonObject(args);

  async function run() {
    if (!("value" in parsed)) return;
    setBusy(true);
    try {
      const v = (await data(api.POST("/admin/v1/mcp_servers/{id}/tools/call", { params: { path: { id: server } }, body: { tool, arguments: parsed.value } as never }))) as unknown as { result?: unknown; error?: string; ms: number };
      setAnswer(v);
    } catch (e) {
      setAnswer({ error: e instanceof Error ? e.message : "The call failed", ms: 0 });
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle>Try a tool</CardTitle>
        <CardDescription>Calls it as the gateway would, with the server&apos;s headers. Not recorded or charged.</CardDescription>
      </CardHeader>
      <CardContent>
        <form
          className="grid gap-3"
          aria-label="Try a tool"
          onSubmit={(e) => {
            e.preventDefault();
            void run();
          }}
        >
          <Field id="try-tool" label="Tool">
            <Select value={tool} onValueChange={setTool}>
              <SelectTrigger id="try-tool">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {tools.map((t) => (
                  <SelectItem key={t} value={t}>
                    {t}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </Field>
          <Field id="try-args" label="Arguments (JSON)" error={"error" in parsed ? parsed.error : undefined}>
            <Textarea {...described("try-args", "error" in parsed ? parsed.error : undefined)} className="font-mono" rows={4} value={args} onChange={(e) => setArgs(e.target.value)} />
          </Field>
          <div className="flex justify-end">
            <Button type="submit" disabled={busy || !("value" in parsed)}>
              {busy ? <LoaderCircleIcon className="animate-spin" /> : <PlayIcon />} Call
            </Button>
          </div>
        </form>
        {answer && (
          <div className="mt-4 grid gap-1" role="status" aria-label="Tool result">
            <p className="text-xs text-muted-foreground">{answer.error ? "Failed" : "Answered"} in {answer.ms} ms</p>
            <pre className={`max-h-72 overflow-auto rounded-md border p-3 text-xs ${answer.error ? "text-destructive" : ""}`} data-testid="tool-result">
              {answer.error ?? JSON.stringify(answer.result, null, 2)}
            </pre>
          </div>
        )}
      </CardContent>
    </Card>
  );
}

function ServerFormBody({ server, onSaved }: { server?: Server; onSaved: () => void }) {
  const { can, canAt } = useSession();
  const shared = canAt("mcp_servers:write", { type: "instance" });
  const orgs = useOrganizations(can("organizations:read"));
  const [f, setF] = useState<ServerForm>({
    name: server?.name ?? "",
    description: server?.description ?? "",
    url: server?.url ?? "",
    owner: server ? (server.organization_id ?? SHARED) : shared ? SHARED : "",
    headers: [],
    changeHeaders: !server,
    allowedTools: server?.allowed_tools ?? [],
    availableToAll: server?.available_to_all ?? false,
    enabled: server?.enabled ?? true,
    timeoutMs: String(server?.timeout_ms ?? 30000),
    costPerCall: server?.cost_per_call ?? "",
    toolCosts: Object.entries(server?.tool_costs ?? {}).map(([tool, cost]) => ({ tool, cost })),
  });
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const errors = tried ? serverProblems(f) : {};
  const set = <K extends keyof ServerForm>(k: K, v: ServerForm[K]) => setF((x) => ({ ...x, [k]: v }));
  const setToolCost = (i: number, part: "tool" | "cost", v: string) => set("toolCosts", f.toolCosts.map((t, j) => (j === i ? { ...t, [part]: v } : t)));
  const setHeader = (i: number, part: "name" | "value", v: string) => set("headers", f.headers.map((h, j) => (j === i ? { ...h, [part]: v } : h)));

  async function save() {
    setTried(true);
    if (Object.keys(serverProblems(f)).length > 0) return;
    setBusy(true);
    try {
      const body = serverBody(f) as never;
      if (server) await data(api.PUT("/admin/v1/mcp_servers/{id}", { params: { path: { id: server.id! } }, body }));
      else await data(api.POST("/admin/v1/mcp_servers", { body }));
      toast.success(server ? "Server saved" : "Server added");
      onSaved();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not save the server");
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
      <Field id="s-name" label="Name" hint="Callers see its tools as <name>__<tool>; grants follow a rename." error={errors.name}>
        <Input {...described("s-name", errors.name, true)} value={f.name} autoComplete="off" onChange={(e) => set("name", e.target.value)} />
      </Field>
      <Field id="s-url" label="Address" hint="Its streamable HTTP endpoint, such as https://mcp.example.com/mcp." error={errors.url}>
        <Input {...described("s-url", errors.url, true)} value={f.url} autoComplete="off" onChange={(e) => set("url", e.target.value)} />
      </Field>
      <Field id="s-description" label="Description" hint="Optional.">
        <Textarea {...described("s-description", undefined, true)} value={f.description} onChange={(e) => set("description", e.target.value)} />
      </Field>
      <fieldset className="grid gap-2">
        <legend className="mb-1 text-sm font-medium">Headers</legend>
        {server && (
          <div className="flex items-center gap-2">
            <Checkbox id="s-change-headers" checked={f.changeHeaders} onCheckedChange={(v) => setF((x) => ({ ...x, changeHeaders: v === true, headers: [] }))} />
            <Label htmlFor="s-change-headers" className="font-normal">
              Replace its headers{server.header_names.length > 0 ? ` (now ${server.header_names.join(", ")})` : ""}
            </Label>
          </div>
        )}
        {f.changeHeaders && (
          <>
            {f.headers.map((h, i) => (
              <div key={i} className="flex gap-2">
                <Input aria-label={`Header ${i + 1} name`} placeholder="authorization" value={h.name} onChange={(e) => setHeader(i, "name", e.target.value)} />
                <Input aria-label={`Header ${i + 1} value`} type="password" autoComplete="off" placeholder="Value" value={h.value} onChange={(e) => setHeader(i, "value", e.target.value)} />
                <Button type="button" variant="ghost" size="icon" aria-label={`Remove header ${i + 1}`} onClick={() => set("headers", f.headers.filter((_, j) => j !== i))}>
                  <XIcon />
                </Button>
              </div>
            ))}
            <div>
              <Button type="button" variant="outline" size="sm" onClick={() => set("headers", [...f.headers, { name: "", value: "" }])}>
                <PlusIcon /> Add a header
              </Button>
            </div>
          </>
        )}
        {errors.headers && (
          <p role="alert" className="text-xs text-destructive">
            {errors.headers}
          </p>
        )}
      </fieldset>
      <Field id="s-tools" label="Offer only these tools" hint="Leave empty to offer every tool it lists." error={errors.allowedTools}>
        <ListInput id="s-tools" value={f.allowedTools} onChange={(v) => set("allowedTools", v)} invalid={!!errors.allowedTools} describedBy={errors.allowedTools ? "s-tools-error" : "s-tools-hint"} />
      </Field>
      <Field id="s-timeout" label="Time limit for a call (ms)" error={errors.timeoutMs}>
        <Input {...described("s-timeout", errors.timeoutMs)} inputMode="numeric" value={f.timeoutMs} onChange={(e) => set("timeoutMs", e.target.value)} />
      </Field>
      <Field id="s-cost" label="A tool call costs (dollars)" hint="Optional. Recorded against the caller and their budgets; a call the tool reports as failed costs nothing." error={errors.costPerCall}>
        <Input {...described("s-cost", errors.costPerCall, true)} inputMode="decimal" value={f.costPerCall} onChange={(e) => set("costPerCall", e.target.value)} />
      </Field>
      <fieldset className="grid gap-2">
        <legend className="mb-1 text-sm font-medium">Prices for particular tools</legend>
        {f.toolCosts.map((t, i) => (
          <div key={i} className="flex gap-2">
            <Input aria-label={`Priced tool ${i + 1}`} placeholder="Tool" value={t.tool} onChange={(e) => setToolCost(i, "tool", e.target.value)} />
            <Input aria-label={`Priced tool ${i + 1} cost`} inputMode="decimal" placeholder="Dollars" value={t.cost} onChange={(e) => setToolCost(i, "cost", e.target.value)} />
            <Button type="button" variant="ghost" size="icon" aria-label={`Remove priced tool ${i + 1}`} onClick={() => set("toolCosts", f.toolCosts.filter((_, j) => j !== i))}>
              <XIcon />
            </Button>
          </div>
        ))}
        <div>
          <Button type="button" variant="outline" size="sm" onClick={() => set("toolCosts", [...f.toolCosts, { tool: "", cost: "" }])}>
            <PlusIcon /> Price a tool
          </Button>
        </div>
        {errors.toolCosts && (
          <p role="alert" className="text-xs text-destructive">
            {errors.toolCosts}
          </p>
        )}
      </fieldset>
      {!server && (
        <Field id="s-owner" label="Belongs to" hint={f.owner === SHARED ? "Any organization may be granted a shared server." : "Only that organization's keys, teams and projects may be granted it."} error={errors.owner}>
          <Select value={f.owner} onValueChange={(v) => set("owner", v)}>
            <SelectTrigger id="s-owner" aria-invalid={!!errors.owner}>
              <SelectValue placeholder="Choose an organization" />
            </SelectTrigger>
            <SelectContent>
              {shared && <SelectItem value={SHARED}>Shared by everyone</SelectItem>}
              {(orgs.data?.data ?? [])
                .filter((o) => canAt("mcp_servers:write", { type: "organization", id: o.id }))
                .map((o) => (
                  <SelectItem key={o.id} value={o.id}>
                    {o.name}
                  </SelectItem>
                ))}
            </SelectContent>
          </Select>
        </Field>
      )}
      <div className="flex items-center gap-2">
        <Checkbox id="s-all" checked={f.availableToAll} onCheckedChange={(v) => set("availableToAll", v === true)} />
        <Label htmlFor="s-all" className="font-normal">
          Open to every caller{f.owner !== SHARED && f.owner ? " in its organization" : ""}, without a grant
        </Label>
      </div>
      <div className="flex items-center gap-2">
        <Checkbox id="s-enabled" checked={f.enabled} onCheckedChange={(v) => set("enabled", v === true)} />
        <Label htmlFor="s-enabled" className="font-normal">
          On
        </Label>
      </div>
      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />}
          {server ? "Save" : "Add server"}
        </Button>
      </div>
    </form>
  );
}
