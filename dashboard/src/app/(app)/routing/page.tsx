"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, RotateCcwIcon } from "lucide-react";
import { useEffect, useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { described, Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { AliasEditor } from "@/components/routing/alias-editor";
import { FallbackEditor } from "@/components/routing/fallback-editor";
import { ErrorState, PageHeader } from "@/components/states";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { dateTime } from "@/lib/format";
import { differences, ERROR_LABEL, FALLBACK_KINDS, formOf, problems, settingsOf, STRATEGIES, type RoutingForm } from "@/lib/routing";

function Num({ id, label, hint, value, onChange, error, disabled, suffix }: { id: string; label: string; hint?: string; value: string; onChange: (v: string) => void; error?: string; disabled?: boolean; suffix?: string }) {
  return (
    <Field id={id} label={label} hint={hint} error={error}>
      <div className="flex items-center gap-2">
        <Input {...described(id, error, !!hint)} inputMode="decimal" value={value} onChange={(e) => onChange(e.target.value)} disabled={disabled} className="w-32" />
        {suffix && <span className="text-sm text-muted-foreground">{suffix}</span>}
      </div>
    </Field>
  );
}

export default function RoutingPage() {
  const { canAt } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const settings = useQuery({ queryKey: ["routing"], queryFn: () => data(api.GET("/admin/v1/router/settings")) });
  const [form, setForm] = useState<RoutingForm | null>(null);
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const write = canAt("deployments:write", { type: "instance" });
  const view = settings.data;

  // The form starts from what is in use, and starts again when that changes.
  useEffect(() => {
    if (view) setForm(formOf(view.settings));
  }, [view]);

  if (settings.error) return <ErrorState error={settings.error} retry={() => settings.refetch()} />;
  if (!view || !form)
    return (
      <>
        <PageHeader title="Routing" />
        <Skeleton className="h-96" />
      </>
    );

  const groups = view.groups;
  const errors = tried ? problems(form, groups) : {};
  const set = <K extends keyof RoutingForm>(k: K, v: RoutingForm[K]) => setForm((f) => (f ? { ...f, [k]: v } : f));
  const valid = Object.keys(problems(form, groups)).length === 0;
  const changed = valid ? differences(view.settings, settingsOf(form)) : [];
  const fromFile = differences(view.file, view.settings);

  async function save() {
    setTried(true);
    if (!form || Object.keys(problems(form, groups)).length) return;
    setBusy(true);
    try {
      const next = await data(api.PUT("/admin/v1/router/settings", { body: settingsOf(form) }));
      queryClient.setQueryData(["routing"], next);
      setTried(false);
      toast.success("Saved: every instance routes this way from the next request");
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not save them.");
    } finally {
      setBusy(false);
    }
  }

  return (
    <>
      <PageHeader
        title="Routing"
        description="How a model group's deployments are chosen, how failures are retried and cooled down, and where requests go when a group fails. Changes apply on every instance, without a restart."
        actions={
          write &&
          view.source === "runtime" && (
            <Button
              variant="outline"
              onClick={() =>
                confirm({
                  title: "Go back to the configuration file's settings?",
                  body: fromFile.length ? `These differ from the file's and would change back: ${fromFile.join(", ")}.` : "They are the same as the file's.",
                  confirm: "Go back",
                  done: "Back to the configuration file's settings",
                  action: async () => {
                    await data(api.DELETE("/admin/v1/router/settings"));
                    await queryClient.invalidateQueries({ queryKey: ["routing"] });
                  },
                })
              }
            >
              <RotateCcwIcon /> Use the file&apos;s settings
            </Button>
          )
        }
      />
      <p className="text-sm text-muted-foreground" data-testid="routing-source">
        {view.source === "runtime" ? (
          <>
            <Badge variant="secondary">Changed here</Badge> {view.updated_at ? `on ${dateTime(view.updated_at)}` : ""}
            {view.updated_by ? ` by ${view.updated_by}` : ""}, in place of the configuration file&apos;s.
          </>
        ) : (
          <>
            <Badge variant="outline">Configuration file</Badge> These are the file&apos;s settings.
          </>
        )}
      </p>
      {!write && (
        <Alert>
          <AlertDescription>Only instance administrators who may change deployments can change these.</AlertDescription>
        </Alert>
      )}

      <fieldset disabled={!write || busy} className="grid gap-6">
        <Card>
          <CardHeader>
            <CardTitle>Choosing a deployment</CardTitle>
          </CardHeader>
          <CardContent className="grid gap-4">
            <Field id="r-strategy" label="Strategy" hint={STRATEGIES.find((s) => s.value === form.strategy)?.hint}>
              <Select value={form.strategy} onValueChange={(v) => set("strategy", v as RoutingForm["strategy"])} disabled={!write}>
                <SelectTrigger id="r-strategy" className="w-64" aria-describedby="r-strategy-hint">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {STRATEGIES.map((s) => (
                    <SelectItem key={s.value} value={s.value}>
                      {s.label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Field>
            {form.strategy === "latency-based" && (
              <Num id="r-buffer" label="Among those within" suffix="% of the quickest" value={form.latency_buffer_percent} onChange={(v) => set("latency_buffer_percent", v)} error={errors.latency_buffer_percent} />
            )}
            <div className="flex items-start gap-2">
              <Checkbox id="r-tags" checked={form.enable_tag_filtering} onCheckedChange={(v) => set("enable_tag_filtering", v === true)} aria-describedby="r-tags-hint" className="mt-0.5" />
              <div className="grid gap-0.5">
                <Label htmlFor="r-tags" className="font-normal">
                  Route by tags
                </Label>
                <p id="r-tags-hint" className="text-xs text-muted-foreground">
                  A request with tags goes only to deployments with one of them; one without, to deployments tagged default where there are any.
                </p>
              </div>
            </div>
            <Num id="r-queue" label="Wait for room" hint="How long a request may wait when every deployment is at its limit. 0 refuses at once, unless the request sets a priority." suffix="ms" value={form.queue_timeout_ms} onChange={(v) => set("queue_timeout_ms", v)} error={errors.queue_timeout_ms} />
            <p className="text-sm text-muted-foreground">
              Deployments whose last health check failed are {view.exclude_unhealthy ? "skipped" : "not skipped"}; that is set with health checks in the configuration file.
            </p>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>Time limits</CardTitle>
            <CardDescription>A call and a stream, for deployments without their own; and a whole request.</CardDescription>
          </CardHeader>
          <CardContent className="grid gap-4 sm:grid-cols-2">
            <Num id="r-timeout" label="A call may take" suffix="seconds" value={form.timeout_secs} onChange={(v) => set("timeout_secs", v)} error={errors.timeout_secs} />
            <Num id="r-stream" label="A stream may go quiet for" suffix="seconds" value={form.stream_timeout_secs} onChange={(v) => set("stream_timeout_secs", v)} error={errors.stream_timeout_secs} />
            <Num id="r-total" label="A request may take in all" hint="Retries, waiting and fallbacks included. Empty for no limit." suffix="seconds" value={form.total_timeout_secs} onChange={(v) => set("total_timeout_secs", v)} error={errors.total_timeout_secs} />
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>Retries and cooldowns</CardTitle>
            <CardDescription>A failure put down to the provider is retried on another deployment of the group where there is one; a deployment that keeps failing is rested.</CardDescription>
          </CardHeader>
          <CardContent className="grid gap-4">
            <div className="grid gap-4 sm:grid-cols-3">
              <Num id="r-retries" label="Retries" value={form.num_retries} onChange={(v) => set("num_retries", v)} error={errors.num_retries} />
              <Num id="r-backoff" label="First wait" hint="Each later one doubles, with jitter." suffix="ms" value={form.retry_backoff_ms} onChange={(v) => set("retry_backoff_ms", v)} error={errors.retry_backoff_ms} />
              <Num id="r-maxbackoff" label="Longest wait" suffix="ms" value={form.max_backoff_ms} onChange={(v) => set("max_backoff_ms", v)} error={errors.max_backoff_ms} />
              <Num id="r-fails" label="Failures a minute before resting" value={form.allowed_fails} onChange={(v) => set("allowed_fails", v)} error={errors.allowed_fails} />
              <Num id="r-cooldown" label="Rest for" suffix="seconds" value={form.cooldown_secs} onChange={(v) => set("cooldown_secs", v)} error={errors.cooldown_secs} />
              <Num id="r-maxcooldown" label="Longest rest" hint="Rests double after each failed try once one ends." suffix="seconds" value={form.max_cooldown_secs} onChange={(v) => set("max_cooldown_secs", v)} error={errors.max_cooldown_secs} />
              <Num id="r-probes" label="Tries let through after a rest" value={form.half_open_probes} onChange={(v) => set("half_open_probes", v)} error={errors.half_open_probes} />
            </div>
            <p className="text-sm text-muted-foreground">Credentials refused, a missing model and rate limits rest a deployment at once.</p>
            <Table aria-label="By kind of failure">
              <TableHeader>
                <TableRow>
                  <TableHead>Kind of failure</TableHead>
                  <TableHead>Retries</TableHead>
                  <TableHead>Failures before resting</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {view.error_codes.map((code) => (
                  <TableRow key={code}>
                    <TableCell>{ERROR_LABEL[code] ?? code}</TableCell>
                    <TableCell>
                      <Input
                        aria-label={`Retries when ${ERROR_LABEL[code] ?? code}`}
                        className="w-24"
                        inputMode="numeric"
                        placeholder={form.num_retries}
                        value={form.retry_policy[code] ?? ""}
                        onChange={(e) => set("retry_policy", { ...form.retry_policy, [code]: e.target.value })}
                      />
                    </TableCell>
                    <TableCell>
                      <Input
                        aria-label={`Failures before resting when ${ERROR_LABEL[code] ?? code}`}
                        className="w-24"
                        inputMode="numeric"
                        placeholder={form.allowed_fails}
                        value={form.allowed_fails_policy[code] ?? ""}
                        onChange={(e) => set("allowed_fails_policy", { ...form.allowed_fails_policy, [code]: e.target.value })}
                      />
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
            {(errors.retry_policy || errors.allowed_fails_policy) && (
              <p role="alert" className="text-xs text-destructive">
                {errors.retry_policy ?? errors.allowed_fails_policy}
              </p>
            )}
            <p className="text-xs text-muted-foreground">Empty uses the counts above.</p>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>Fallbacks</CardTitle>
            <CardDescription>Where a request goes when its group cannot answer, as long as the caller may use the group it falls back to.</CardDescription>
          </CardHeader>
          <CardContent className="grid gap-6">
            {FALLBACK_KINDS.map((k) => (
              <div key={k.key} className="grid gap-2">
                <div>
                  <h3 className="text-sm font-medium">{k.label}</h3>
                  <p className="text-xs text-muted-foreground">{k.hint}</p>
                </div>
                <FallbackEditor id={`r-${k.key}`} name={k.label} rows={form[k.key]} onChange={(rows) => set(k.key, rows)} groups={groups} error={errors[k.key]} />
              </div>
            ))}
            <Field id="r-default" label="For any group without its own list" error={errors.default_fallbacks}>
              <ListInput id="r-default" value={form.default_fallbacks} onChange={(v) => set("default_fallbacks", v)} suggestions={groups} validate={(g) => (!groups.includes(g) ? `There is no group ${g}.` : undefined)} />
            </Field>
            <Num id="r-maxfb" label="Groups tried at most" value={form.max_fallbacks} onChange={(v) => set("max_fallbacks", v)} error={errors.max_fallbacks} />
          </CardContent>
        </Card>
        <Card>
          <CardHeader>
            <CardTitle>Aliases</CardTitle>
            <CardDescription>
              Other names callers may use for a model group, such as an old name kept working after a rename. A caller allowed the group may use its aliases.
            </CardDescription>
          </CardHeader>
          <CardContent>
            <AliasEditor rows={form.aliases} onChange={(rows) => set("aliases", rows)} groups={groups} error={errors.aliases} />
          </CardContent>
        </Card>
      </fieldset>

      {write && (
        <div className="sticky bottom-0 flex flex-wrap items-center justify-end gap-3 border-t bg-background py-3">
          <span className="text-sm text-muted-foreground" aria-live="polite">
            {!valid && tried ? "Some settings need attention." : changed.length ? `Changes: ${changed.join(", ")}` : "No changes."}
          </span>
          <Button variant="ghost" onClick={() => setForm(formOf(view.settings))} disabled={busy || changed.length === 0}>
            Undo changes
          </Button>
          <Button onClick={save} disabled={busy || (valid && changed.length === 0)}>
            {busy && <LoaderCircleIcon className="animate-spin" />} Save
          </Button>
        </div>
      )}
      {dialog}
    </>
  );
}
