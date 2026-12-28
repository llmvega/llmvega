"use client";

import { useInfiniteQuery, useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PencilIcon, PlusIcon, SendIcon, Trash2Icon, TriangleAlertIcon } from "lucide-react";
import Link from "next/link";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { described, Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { EmptyState, ErrorState, PageHeader } from "@/components/states";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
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
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { dateTime } from "@/lib/format";
import {
  ALERT_KINDS,
  describeKinds,
  describeRepeat,
  describeTargets,
  EMPTY_RULE,
  FORMAT_LABEL,
  isEmail,
  KIND_LABEL,
  ruleBody,
  ruleForm,
  ruleName,
  ruleProblems,
  WEBHOOK_FORMATS,
  type AlertNotification,
  type AlertRule,
  type RuleForm,
  type WebhookFormat,
} from "@/lib/alerts";

export default function AlertsPage() {
  const { canAt } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [editing, setEditing] = useState<AlertRule | "new" | null>(null);
  const [testing, setTesting] = useState<string | null>(null);
  const [tests, setTests] = useState<Record<string, string>>({});
  const writable = canAt("alerts:write", { type: "instance" });
  const rules = useQuery({
    queryKey: ["alert-rules"],
    queryFn: async () => (await data(api.GET("/admin/v1/alert_rules"))) as unknown as { data: AlertRule[]; email_configured: boolean },
  });
  const list = rules.data?.data ?? [];
  const mail = rules.data?.email_configured ?? true;
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["alert-rules"] });

  async function test(r: AlertRule) {
    setTesting(r.id);
    try {
      const out = (await data(api.POST("/admin/v1/alert_rules/{id}/test", { params: { path: { id: r.id } } }))) as unknown as {
        results: { email?: string; webhook?: string; sent: boolean; error?: string }[];
      };
      const to = (x: { email?: string; webhook?: string }) => x.email ?? `the webhook at ${x.webhook}`;
      const failed = out.results.filter((x) => !x.sent);
      setTests((t) => ({
        ...t,
        [r.id]:
          out.results.length === 0
            ? "Nothing to send to."
            : failed.length === 0
              ? `Test sent to ${out.results.map(to).join(", ")}.`
              : `Not sent to ${failed.map((x) => `${to(x)} (${x.error ?? "no reason given"})`).join(", ")}.`,
      }));
    } catch (e) {
      setTests((t) => ({ ...t, [r.id]: e instanceof Error ? e.message : "Could not send a test" }));
    } finally {
      setTesting(null);
    }
  }

  return (
    <>
      <PageHeader
        title="Alerts"
        description="Who is emailed or messaged about what: budgets running out, deployments and models going down, failures and slow requests, log destinations failing, and a daily report."
        actions={
          writable && (
            <Button onClick={() => setEditing("new")}>
              <PlusIcon /> Add a rule
            </Button>
          )
        }
      />
      {!mail && (
        <Alert>
          <TriangleAlertIcon />
          <AlertTitle>This gateway cannot send email</AlertTitle>
          <AlertDescription>
            Alerts can still go to Slack, Teams, Discord or any webhook. To email them too, set <code>email</code> and <code>server.public_url</code> in the configuration file. <Link href="/settings#mail" className="underline underline-offset-4">Mail settings</Link>
          </AlertDescription>
        </Alert>
      )}
      {rules.error ? (
        <ErrorState error={rules.error} retry={() => rules.refetch()} />
      ) : rules.isPending ? (
        <Skeleton className="h-40" />
      ) : list.length === 0 ? (
        <EmptyState
          title="No alert rules"
          action={
            writable && (
              <Button onClick={() => setEditing("new")}>
                <PlusIcon /> Add a rule
              </Button>
            )
          }
        >
          Nobody is told about anything yet.
        </EmptyState>
      ) : (
        <div className="rounded-lg border">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Rule</TableHead>
                <TableHead>About</TableHead>
                <TableHead>Sends to</TableHead>
                <TableHead>Repeats</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {list.map((r) => (
                <TableRow key={r.id} data-testid={`rule-${r.name}`}>
                  <TableCell className="align-top">
                    <div className="font-mono font-medium">{r.name}</div>
                    <div className="mt-1 flex flex-wrap gap-1">
                      {r.enabled ? <Badge variant="secondary">On</Badge> : <Badge variant="outline">Off</Badge>}
                      {r.source === "file" && <Badge variant="outline">Configuration file</Badge>}
                    </div>
                    {tests[r.id] && (
                      <p className="mt-1 max-w-72 text-xs" role="status" data-testid={`rule-test-${r.name}`}>
                        {tests[r.id]}
                      </p>
                    )}
                  </TableCell>
                  <TableCell className="max-w-80 align-top text-muted-foreground">{describeKinds(r.kinds)}</TableCell>
                  <TableCell className="max-w-80 align-top break-words">{describeTargets(r)}</TableCell>
                  <TableCell className="align-top text-muted-foreground">at most {describeRepeat(r.repeat_after_mins)}</TableCell>
                  <TableCell className="text-right align-top">
                    {writable && (
                      <div className="flex justify-end gap-1">
                        <Button variant="ghost" size="icon" aria-label={`Send a test for ${r.name}`} disabled={testing === r.id || (!mail && (r.webhooks?.length ?? 0) === 0)} onClick={() => test(r)}>
                          {testing === r.id ? <LoaderCircleIcon className="animate-spin" /> : <SendIcon />}
                        </Button>
                        {r.source === "api" && (
                          <>
                            <Button variant="ghost" size="icon" aria-label={`Edit ${r.name}`} onClick={() => setEditing(r)}>
                              <PencilIcon />
                            </Button>
                            <Button
                              variant="ghost"
                              size="icon"
                              aria-label={`Remove ${r.name}`}
                              onClick={() =>
                                confirm({
                                  title: `Remove ${r.name}?`,
                                  body: "Nobody is alerted by it any more, and what it had sent is forgotten, so an alert still going on may be sent again by another rule.",
                                  confirm: "Remove",
                                  destructive: true,
                                  done: "Rule removed",
                                  action: async () => {
                                    await data(api.DELETE("/admin/v1/alert_rules/{id}", { params: { path: { id: r.id } } }));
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
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}

      <History rules={list} />

      <Dialog open={editing !== null} onOpenChange={(open) => !open && setEditing(null)}>
        <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-xl">
          <DialogHeader>
            <DialogTitle>{editing === "new" ? "Add an alert rule" : `Edit ${editing?.name ?? ""}`}</DialogTitle>
            <DialogDescription>It applies on every instance from the next check.</DialogDescription>
          </DialogHeader>
          {editing !== null && (
            <RuleFormBody
              rule={editing === "new" ? undefined : editing}
              mail={mail}
              onSaved={() => {
                setEditing(null);
                void refresh();
              }}
            />
          )}
        </DialogContent>
      </Dialog>
      {dialog}
    </>
  );
}

function RuleFormBody({ rule, mail, onSaved }: { rule?: AlertRule; mail: boolean; onSaved: () => void }) {
  const [f, setF] = useState<RuleForm>(rule ? ruleForm(rule) : EMPTY_RULE);
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const set = <K extends keyof RuleForm>(k: K, v: RuleForm[K]) => setF((x) => ({ ...x, [k]: v }));
  const errors = tried ? ruleProblems(f, mail) : {};

  async function save() {
    setTried(true);
    if (Object.keys(ruleProblems(f, mail)).length > 0) return;
    setBusy(true);
    try {
      const body = ruleBody(f);
      if (rule) await data(api.PUT("/admin/v1/alert_rules/{id}", { params: { path: { id: rule.id } }, body }));
      else await data(api.POST("/admin/v1/alert_rules", { body }));
      toast.success(rule ? "Rule saved" : "Rule added");
      onSaved();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not save the rule");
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
      <Field id="r-name" label="Name" hint="Letters, digits, - and _." error={errors.name}>
        <Input {...described("r-name", errors.name, true)} value={f.name} autoComplete="off" onChange={(e) => set("name", e.target.value)} />
      </Field>
      <Field id="r-emails" label="Email" hint={mail ? "Type an address and press Enter. Up to 50." : "This gateway cannot send email."} error={errors.emails}>
        <ListInput id="r-emails" value={f.emails} onChange={(v) => set("emails", v)} placeholder="oncall@example.com" invalid={!!errors.emails} describedBy={errors.emails ? "r-emails-error" : "r-emails-hint"} validate={(v) => (isEmail(v) ? undefined : "Not an email address.")} />
      </Field>
      <fieldset className="grid gap-2" aria-describedby={errors.webhooks ? "r-webhooks-error" : "r-webhooks-hint"}>
        <legend className="mb-1 text-sm font-medium">Webhooks</legend>
        <p id="r-webhooks-hint" className="text-xs text-muted-foreground">
          A Slack, Teams or Discord webhook, or any address that takes JSON. Addresses are kept encrypted and never shown again. Up to 10.
        </p>
        {!f.replace_webhooks ? (
          <div className="flex flex-wrap items-center gap-2 text-sm">
            <span data-testid="kept-webhooks">
              Keeps its {f.kept_webhooks === 1 ? "webhook" : `${f.kept_webhooks} webhooks`}: {(rule?.webhooks ?? []).map((w) => `${FORMAT_LABEL[w.format] ?? w.format} (${w.host})`).join(", ")}
            </span>
            <Button type="button" variant="outline" size="sm" onClick={() => setF((x) => ({ ...x, replace_webhooks: true, webhooks: [] }))}>
              Replace them
            </Button>
          </div>
        ) : (
          <>
            {f.webhooks.map((w, i) => (
              <div key={i} className="flex gap-2">
                <Select value={w.format} onValueChange={(v) => set("webhooks", f.webhooks.map((x, j) => (j === i ? { ...x, format: v as WebhookFormat } : x)))}>
                  <SelectTrigger className="w-36 shrink-0" aria-label={`Webhook ${i + 1} format`}>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    {WEBHOOK_FORMATS.map((o) => (
                      <SelectItem key={o.value} value={o.value}>
                        {o.label}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
                <Input
                  aria-label={`Webhook ${i + 1} address`}
                  aria-invalid={!!errors.webhooks}
                  placeholder="https://hooks.slack.com/services/…"
                  autoComplete="off"
                  value={w.url}
                  onChange={(e) => set("webhooks", f.webhooks.map((x, j) => (j === i ? { ...x, url: e.target.value } : x)))}
                />
                <Button type="button" variant="ghost" size="icon" aria-label={`Remove webhook ${i + 1}`} onClick={() => set("webhooks", f.webhooks.filter((_, j) => j !== i))}>
                  <Trash2Icon />
                </Button>
              </div>
            ))}
            {f.webhooks.length < 10 && (
              <div>
                <Button type="button" variant="outline" size="sm" onClick={() => set("webhooks", [...f.webhooks, { url: "", format: "slack" }])}>
                  <PlusIcon /> Add a webhook
                </Button>
              </div>
            )}
          </>
        )}
        {errors.webhooks && (
          <p id="r-webhooks-error" className="text-sm text-destructive">
            {errors.webhooks}
          </p>
        )}
      </fieldset>
      <fieldset className="grid gap-2">
        <legend className="mb-1 text-sm font-medium">About</legend>
        <p className="text-xs text-muted-foreground">Choose none for everything, including kinds added later.</p>
        <div className="grid gap-2 sm:grid-cols-2">
          {ALERT_KINDS.map((k) => (
            <div key={k.value} className="flex items-center gap-2">
              <Checkbox
                id={`r-kind-${k.value}`}
                checked={f.kinds.includes(k.value)}
                onCheckedChange={(v) => set("kinds", v === true ? [...f.kinds, k.value] : f.kinds.filter((x) => x !== k.value))}
              />
              <Label htmlFor={`r-kind-${k.value}`} className="font-normal">
                {k.label}
              </Label>
            </div>
          ))}
        </div>
      </fieldset>
      <Field id="r-repeat" label="Send again after (minutes)" hint="The same alert, about the same thing, while it lasts." error={errors.repeat_after_mins}>
        <Input {...described("r-repeat", errors.repeat_after_mins, true)} inputMode="numeric" className="w-32" value={f.repeat_after_mins} onChange={(e) => set("repeat_after_mins", e.target.value)} />
      </Field>
      <div className="flex items-center gap-2">
        <Checkbox id="r-enabled" checked={f.enabled} onCheckedChange={(v) => set("enabled", v === true)} />
        <Label htmlFor="r-enabled" className="font-normal">
          On
        </Label>
      </div>
      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />}
          {rule ? "Save" : "Add rule"}
        </Button>
      </div>
    </form>
  );
}

interface HistoryPage {
  data: AlertNotification[];
  next_cursor: string | null;
  has_more: boolean;
}

function History({ rules }: { rules: AlertRule[] }) {
  const [kind, setKind] = useState("all");
  const [open, setOpen] = useState<string | null>(null);
  const history = useInfiniteQuery({
    queryKey: ["alert-history", kind],
    initialPageParam: undefined as string | undefined,
    queryFn: async ({ pageParam }) =>
      (await data(api.GET("/admin/v1/alerts", { params: { query: { limit: "50", ...(kind !== "all" ? { kind } : {}), ...(pageParam ? { cursor: pageParam } : {}) } } }))) as unknown as HistoryPage,
    getNextPageParam: (last) => (last.has_more ? (last.next_cursor ?? undefined) : undefined),
  });
  const rows = history.data?.pages.flatMap((p) => p.data) ?? [];

  return (
    <Card>
      <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-4">
        <div className="grid gap-1.5">
          <CardTitle>Sent</CardTitle>
          <CardDescription>The last 30 days, newest first. Tests are not listed.</CardDescription>
        </div>
        <Select value={kind} onValueChange={setKind}>
          <SelectTrigger className="w-64" aria-label="About">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">About anything</SelectItem>
            {ALERT_KINDS.map((k) => (
              <SelectItem key={k.value} value={k.value}>
                {k.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </CardHeader>
      <CardContent className="grid gap-3">
        {history.error ? (
          <ErrorState error={history.error} retry={() => history.refetch()} />
        ) : history.isPending ? (
          <Skeleton className="h-24" />
        ) : rows.length === 0 ? (
          <p className="text-sm text-muted-foreground">Nothing was sent in this time.</p>
        ) : (
          <Table aria-label="Alerts sent">
            <TableHeader>
              <TableRow>
                <TableHead>When</TableHead>
                <TableHead>About</TableHead>
                <TableHead>Subject</TableHead>
                <TableHead>Rule</TableHead>
                <TableHead>Outcome</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((n) => (
                <TableRow key={n.id}>
                  <TableCell className="whitespace-nowrap align-top text-muted-foreground">{dateTime(n.created_at)}</TableCell>
                  <TableCell className="align-top">
                    {KIND_LABEL[n.kind] ?? n.kind}
                    {n.resolved && <div className="text-xs text-muted-foreground">Over</div>}
                  </TableCell>
                  <TableCell className="max-w-96 align-top">
                    <button type="button" className="text-left underline-offset-4 hover:underline" aria-expanded={open === n.id} onClick={() => setOpen(open === n.id ? null : n.id)}>
                      {n.subject}
                    </button>
                    {open === n.id && <pre className="mt-2 whitespace-pre-wrap rounded-md bg-muted p-2 text-xs">{n.body}</pre>}
                  </TableCell>
                  <TableCell className="align-top font-mono text-xs">{ruleName(n.rule, rules)}</TableCell>
                  <TableCell className="align-top">
                    {n.status === "sent" ? <Badge variant="secondary">Sent to {n.recipients}</Badge> : <Badge variant="destructive">Failed</Badge>}
                    {n.error && <p className="mt-1 max-w-64 text-xs text-destructive">{n.error}</p>}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}
        {history.hasNextPage && (
          <Button variant="outline" className="justify-self-start" disabled={history.isFetchingNextPage} onClick={() => history.fetchNextPage()}>
            {history.isFetchingNextPage && <LoaderCircleIcon className="animate-spin" />} Show older
          </Button>
        )}
      </CardContent>
    </Card>
  );
}
