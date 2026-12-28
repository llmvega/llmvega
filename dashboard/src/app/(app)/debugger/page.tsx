"use client";

import { useQuery } from "@tanstack/react-query";
import { LoaderCircleIcon, WandSparklesIcon } from "lucide-react";
import { useState } from "react";
import { CopyButton } from "@/components/copy-button";
import { ErrorState, PageHeader } from "@/components/states";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { api, data } from "@/lib/api/client";
import { curlOf, describeChange, readRequest, sampleRequest, withModel, type DeploymentRequest, type Preview } from "@/lib/debugger";
import type { Hub } from "@/lib/hub";

/** Shows what each deployment of a model would be sent for a chat request. Nothing is sent. */
export default function DebuggerPage() {
  const hub = useQuery({ queryKey: ["model-hub"], queryFn: async () => (await data(api.GET("/admin/v1/model_hub"))) as unknown as Hub });
  const chatModels = (hub.data?.data ?? []).filter((m) => m.mode === "chat" && !m.name.includes("*")).map((m) => m.name);
  const [text, setText] = useState("");
  const [inputError, setInputError] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<Preview>();
  const [failure, setFailure] = useState<unknown>();
  const current = readRequest(text).request?.model as string | undefined;

  async function show() {
    const { request, error } = readRequest(text);
    setInputError(error);
    if (!request) return;
    setBusy(true);
    setFailure(undefined);
    try {
      setResult((await data(api.POST("/admin/v1/debug/transform", { body: { request } as never }))) as unknown as Preview);
    } catch (e) {
      setResult(undefined);
      setFailure(e);
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="space-y-6">
      <PageHeader title="Request debugger" description="What each provider would be sent for a chat request, as the gateway would translate it. Nothing is sent, and credentials are never shown." />
      <Card>
        <CardHeader>
          <CardTitle>The request</CardTitle>
          <CardDescription>A chat completion request in OpenAI&apos;s format, as a client would send it. A key&apos;s aliases, guardrails and plugins are not applied here.</CardDescription>
        </CardHeader>
        <CardContent className="grid gap-4">
          <div className="flex flex-wrap items-end gap-3">
            <div className="grid gap-1.5">
              <Label htmlFor="dbg-model">Model</Label>
              <Select
                value={current && chatModels.includes(current) ? current : ""}
                onValueChange={(m) => setText((t) => (t.trim() ? withModel(t, m) : sampleRequest(m)))}
              >
                <SelectTrigger id="dbg-model" className="w-64">
                  <SelectValue placeholder="Choose a model" />
                </SelectTrigger>
                <SelectContent>
                  {chatModels.map((m) => (
                    <SelectItem key={m} value={m}>
                      {m}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
            <Button variant="outline" onClick={() => setText(sampleRequest(current ?? chatModels[0] ?? "gpt-4o"))}>
              Start from an example
            </Button>
          </div>
          <div className="grid gap-1.5">
            <Label htmlFor="dbg-request">Request body</Label>
            <Textarea
              id="dbg-request"
              className="min-h-56 font-mono text-xs"
              spellCheck={false}
              value={text}
              aria-invalid={!!inputError}
              aria-describedby={inputError ? "dbg-request-error" : undefined}
              placeholder='{"model": "…", "messages": [{"role": "user", "content": "…"}]}'
              onChange={(e) => setText(e.target.value)}
            />
            {inputError && (
              <p id="dbg-request-error" role="alert" className="text-xs text-destructive">
                {inputError}
              </p>
            )}
          </div>
          <div className="flex justify-end">
            <Button onClick={() => void show()} disabled={busy}>
              {busy ? <LoaderCircleIcon className="animate-spin" /> : <WandSparklesIcon />} Show the requests
            </Button>
          </div>
        </CardContent>
      </Card>
      {failure !== undefined && <ErrorState error={failure} retry={() => void show()} />}
      {result && (
        <section aria-label="Provider requests" className="space-y-4">
          <p className="text-sm text-muted-foreground">
            {result.deployments.length === 1
              ? `${result.model} has one deployment.`
              : `${result.model} has ${result.deployments.length} deployments. Which one a request goes to depends on routing; each would be sent this.`}
          </p>
          {result.deployments.map((d) => (
            <DeploymentCard key={d.deployment} d={d} />
          ))}
        </section>
      )}
    </div>
  );
}

function DeploymentCard({ d }: { d: DeploymentRequest }) {
  const curl = curlOf(d);
  return (
    <Card data-testid={`preview-${d.deployment}`}>
      <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-3">
        <div className="grid gap-1.5">
          <CardTitle className="font-mono">{d.deployment}</CardTitle>
          <CardDescription>
            {d.provider} · {d.model}
          </CardDescription>
        </div>
        {curl && <CopyButton value={curl} label="Copy as curl" />}
      </CardHeader>
      <CardContent className="grid gap-4">
        {d.error ? (
          <Alert variant="destructive">
            <AlertTitle>This request could not be built</AlertTitle>
            <AlertDescription>{d.error}</AlertDescription>
          </Alert>
        ) : (
          <>
            <div className="break-all rounded-md bg-muted px-3 py-2 font-mono text-xs" aria-label="Address">
              <span className="font-semibold">{d.method}</span> {d.url}
            </div>
            {(d.dropped.length > 0 || d.emulated.length > 0) && (
              <ul className="grid gap-1.5" aria-label="Changes for this provider">
                {d.dropped.map((x) => (
                  <li key={`d-${x}`} className="flex items-start gap-2 text-sm">
                    <Badge variant="outline">Left out</Badge>
                    <span>{describeChange(x, "dropped")}</span>
                  </li>
                ))}
                {d.emulated.map((x) => (
                  <li key={`e-${x}`} className="flex items-start gap-2 text-sm">
                    <Badge variant="secondary">Done another way</Badge>
                    <span>{describeChange(x, "emulated")}</span>
                  </li>
                ))}
              </ul>
            )}
            <Table aria-label="Headers">
              <TableHeader>
                <TableRow>
                  <TableHead className="w-64">Header</TableHead>
                  <TableHead>Value</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {d.headers.map(([k, v], i) => (
                  <TableRow key={`${k}-${i}`}>
                    <TableCell className="font-mono text-xs">{k}</TableCell>
                    <TableCell className={`font-mono text-xs ${v === "(hidden)" ? "text-muted-foreground italic" : ""}`}>{v}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
            <div className="grid gap-1.5">
              <p className="text-sm font-medium">Body</p>
              <pre aria-label="Body" className="max-h-96 overflow-auto rounded-md bg-muted p-3 font-mono text-xs">
                {JSON.stringify(d.body, null, 2)}
              </pre>
            </div>
          </>
        )}
      </CardContent>
    </Card>
  );
}
