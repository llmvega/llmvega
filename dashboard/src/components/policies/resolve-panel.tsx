"use client";

import { useQuery } from "@tanstack/react-query";
import { LoaderCircleIcon } from "lucide-react";
import { useState } from "react";
import { useTargetNames } from "@/components/guardrails/target-names";
import { Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { displayName } from "@/components/keys/status";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { RESULT_LABEL } from "@/lib/guardrails";
import { CALL_TYPE_LABEL, describeReason } from "@/lib/policies";

type Resolution = Schemas["Resolution"];
const NONE = "none";

/**
 * Says which guardrails a request like the one described would meet, and why, and runs those that
 * look before the call over a text: the whole pipeline, without calling a model.
 */
export function ResolvePanel() {
  const { can } = useSession();
  const [key, setKey] = useState(NONE);
  const [team, setTeam] = useState(NONE);
  const [model, setModel] = useState("");
  const [tags, setTags] = useState<string[]>([]);
  const [callType, setCallType] = useState("chat");
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<Resolution | null>(null);
  const [error, setError] = useState<string | null>(null);
  const keys = useQuery({
    queryKey: ["keys", "picker"],
    queryFn: () => data(api.GET("/admin/v1/keys", { params: { query: { limit: "200", sort: "created_at", order: "desc" } } })),
    enabled: can("keys:read"),
  });
  const teams = useQuery({
    queryKey: ["teams", "all"],
    queryFn: () => data(api.GET("/admin/v1/teams", { params: { query: { limit: "200" } } })),
    enabled: can("teams:read"),
  });
  const models = useQuery({ queryKey: ["models"], queryFn: () => data(api.GET("/admin/v1/models")), enabled: can("models:read"), retry: false });
  const modelNames = [...new Set((models.data?.data ?? []).map((m) => m.model_group))].sort();
  const names = useTargetNames(result?.reasons ?? []);

  async function run() {
    setBusy(true);
    setError(null);
    try {
      const r = await data(
        api.POST("/admin/v1/policies:resolve", {
          body: {
            ...(key !== NONE ? { key_id: key } : {}),
            ...(team !== NONE ? { team_id: team } : {}),
            ...(model.trim() ? { model: model.trim() } : {}),
            tags,
            call_type: callType,
            ...(text.trim() ? { text } : {}),
          },
        }),
      );
      setResult(r);
    } catch (e) {
      setResult(null);
      setError(e instanceof Error ? e.message : "Could not work it out.");
    } finally {
      setBusy(false);
    }
  }

  const byGuardrail = new Map<string, Resolution["reasons"]>();
  for (const r of result?.reasons ?? []) byGuardrail.set(r.guardrail, [...(byGuardrail.get(r.guardrail) ?? []), r]);

  return (
    <Card>
      <CardHeader>
        <CardTitle>Which guardrails apply?</CardTitle>
        <CardDescription>Describe a request to see each guardrail it would meet and why, and try a text through those that look before the call. Nothing is sent to a model.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4">
        <div className="grid gap-4 sm:grid-cols-2">
          <Field id="r-key" label="Through the key" hint="Its team, project and organization count too.">
            <Select value={key} onValueChange={setKey}>
              <SelectTrigger id="r-key" aria-describedby="r-key-hint">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={NONE}>No key in particular</SelectItem>
                {(keys.data?.data ?? []).map((k) => (
                  <SelectItem key={k.id} value={k.id}>
                    {displayName(k)}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </Field>
          <Field id="r-team" label="Of the team">
            <Select value={team} onValueChange={setTeam}>
              <SelectTrigger id="r-team">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={NONE}>{key !== NONE ? "The key's" : "No team"}</SelectItem>
                {(teams.data?.data ?? []).map((t) => (
                  <SelectItem key={t.id} value={t.id}>
                    {t.name}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </Field>
          <Field id="r-model" label="For the model">
            <Input id="r-model" list="r-model-list" value={model} onChange={(e) => setModel(e.target.value)} autoComplete="off" />
            <datalist id="r-model-list">
              {modelNames.map((n) => (
                <option key={n} value={n} />
              ))}
            </datalist>
          </Field>
          <Field id="r-call" label="Kind of call">
            <Select value={callType} onValueChange={setCallType}>
              <SelectTrigger id="r-call">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {Object.entries(CALL_TYPE_LABEL).map(([v, l]) => (
                  <SelectItem key={v} value={v}>
                    {l}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </Field>
          <Field id="r-tags" label="Carrying the tags">
            <ListInput id="r-tags" value={tags} onChange={setTags} />
          </Field>
        </div>
        <Field id="r-text" label="A user's message to try" hint="Optional.">
          <Textarea id="r-text" aria-describedby="r-text-hint" rows={2} value={text} onChange={(e) => setText(e.target.value)} />
        </Field>
        <div>
          <Button onClick={run} disabled={busy}>
            {busy && <LoaderCircleIcon className="animate-spin" />} Work it out
          </Button>
        </div>
        <div aria-live="polite" className="grid gap-3">
          {error && (
            <p role="alert" className="text-sm text-destructive">
              {error}
            </p>
          )}
          {result && result.guardrails.length === 0 && <p className="text-sm text-muted-foreground">No guardrail applies to a request like this.</p>}
          {result && result.guardrails.length > 0 && (
            <ul className="grid gap-2" aria-label="Guardrails that apply">
              {result.guardrails.map((g) => (
                <li key={g} className="rounded-md border p-3 text-sm" data-testid={`applies-${g}`}>
                  <span className="font-mono font-medium">{g}</span>
                  <ul className="mt-1 list-disc pl-5 text-muted-foreground">
                    {(byGuardrail.get(g) ?? []).map((r, i) => (
                      <li key={i}>{describeReason(r, names.name)}</li>
                    ))}
                  </ul>
                </li>
              ))}
            </ul>
          )}
          {result && result.allowed != null && (
            <div className="grid gap-2" data-testid="trial">
              <p className="text-sm font-medium">{result.allowed ? "The text would reach the model." : "The text would be stopped."}</p>
              <ol className="grid gap-1 text-sm">
                {result.trial.map((t) => (
                  <li key={t.guardrail} className="flex flex-wrap items-center gap-2">
                    <span className="font-mono">{t.guardrail}</span>
                    <Badge variant={t.result === "blocked" || (t.result === "failed" && !t.let_through) ? "destructive" : t.result === "masked" ? "outline" : "secondary"}>{RESULT_LABEL[t.result] ?? t.result}</Badge>
                    <span className="text-muted-foreground">{t.ms} ms</span>
                    {t.reason && <span className="text-muted-foreground">{t.reason}</span>}
                    {t.masked && <span className="break-all">→ {t.masked}</span>}
                  </li>
                ))}
                {result.trial.length === 0 && <li className="text-muted-foreground">None of them looks before the call.</li>}
              </ol>
            </div>
          )}
        </div>
      </CardContent>
    </Card>
  );
}
