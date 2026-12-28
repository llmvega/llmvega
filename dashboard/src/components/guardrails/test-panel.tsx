"use client";

import { LoaderCircleIcon } from "lucide-react";
import { useState } from "react";
import { Field } from "@/components/forms/field";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { api, data } from "@/lib/api/client";
import { describeTest, PHASE_LABEL, type Phase, type TestResult } from "@/lib/guardrails";

const TONE = { ok: "secondary", warn: "outline", bad: "destructive" } as const;

/** Sends one made-up text to a guardrail in use, and shows what it answered and how long it took. */
export function TestPanel({ id, phases }: { id: string; phases: Phase[] }) {
  const [text, setText] = useState("");
  const [phase, setPhase] = useState<Phase>(phases[0] ?? "pre_call");
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<TestResult | null>(null);
  const [error, setError] = useState<string | null>(null);

  async function run() {
    setBusy(true);
    setError(null);
    try {
      const r = await data(api.POST("/admin/v1/guardrails/{id}/test", { params: { path: { id } }, body: { text, phase } }));
      setResult(r as unknown as TestResult);
    } catch (e) {
      setResult(null);
      setError(e instanceof Error ? e.message : "Could not try it.");
    } finally {
      setBusy(false);
    }
  }

  const said = result ? describeTest(result) : null;
  return (
    <Card>
      <CardHeader>
        <CardTitle>Try it</CardTitle>
        <CardDescription>Sends a text to it as a user&apos;s message, without calling a model. Nothing is recorded.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4">
        <Field id="t-text" label="Text">
          <Textarea id="t-text" rows={3} value={text} onChange={(e) => setText(e.target.value)} placeholder="My card number is 4111 1111 1111 1111" />
        </Field>
        <div className="flex flex-wrap items-end gap-3">
          {phases.length > 1 && (
            <Field id="t-phase" label="As if">
              <Select value={phase} onValueChange={(v) => setPhase(v as Phase)}>
                <SelectTrigger id="t-phase" className="w-48">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {phases.map((p) => (
                    <SelectItem key={p} value={p}>
                      {PHASE_LABEL[p]}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Field>
          )}
          <Button onClick={run} disabled={!text.trim() || busy}>
            {busy && <LoaderCircleIcon className="animate-spin" />} Check this text
          </Button>
        </div>
        <div aria-live="polite">
          {error && (
            <p role="alert" className="text-sm text-destructive">
              {error}
            </p>
          )}
          {said && result && (
            <div className="flex flex-wrap items-center gap-2 text-sm" data-testid="test-result">
              <Badge variant={TONE[said.tone]}>{said.tone === "ok" ? "Passed" : said.tone === "warn" ? "Changed" : "Stopped"}</Badge>
              <span className="break-all">{said.text}</span>
              <span className="text-muted-foreground">
                {result.ms} ms{result.cached ? ", from a kept verdict" : ""}
              </span>
            </div>
          )}
        </div>
      </CardContent>
    </Card>
  );
}
