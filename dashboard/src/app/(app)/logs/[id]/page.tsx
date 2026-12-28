"use client";

import { useQuery } from "@tanstack/react-query";
import { ArrowLeftIcon } from "lucide-react";
import Link from "next/link";
import { useParams } from "next/navigation";
import type { ReactNode } from "react";
import { CopyButton } from "@/components/copy-button";
import { Outcome } from "@/components/requests/request-table";
import { ErrorState } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useNames } from "@/lib/entities";
import { count, dateTime, money } from "@/lib/format";
import { costParts, promptCacheSaved, durationMs, firstTokenMs, guardrailOutcomes, millis, PHASES } from "@/lib/requests";

function Facts({ children }: { children: ReactNode }) {
  return <dl className="grid grid-cols-[minmax(8rem,auto)_1fr] gap-x-6 gap-y-2 text-sm">{children}</dl>;
}

function Fact({ label, children }: { label: string; children: ReactNode }) {
  return (
    <>
      <dt className="text-muted-foreground">{label}</dt>
      <dd className="min-w-0 break-words">{children == null || children === false || children === "" ? "—" : children}</dd>
    </>
  );
}

function Named({ kind, id, href }: { kind: string; id: string | null | undefined; href?: string }) {
  const name = useNames(kind, [id]);
  if (!id) return <>—</>;
  return href ? (
    <Link href={href} className="underline-offset-4 hover:underline">
      {name(id)}
    </Link>
  ) : (
    <>{name(id)}</>
  );
}

function Body({ title, value }: { title: string; value: unknown }) {
  const text = typeof value === "string" ? value : JSON.stringify(value, null, 2);
  return (
    <section aria-label={title} className="grid gap-2">
      <div className="flex items-center justify-between gap-2">
        <h3 className="text-sm font-medium">{title}</h3>
        <CopyButton value={text} label={`Copy the ${title.toLowerCase()}`} />
      </div>
      <pre className="max-h-[32rem] overflow-auto rounded-md border bg-muted/40 p-3 text-xs leading-relaxed">{text}</pre>
    </section>
  );
}

export default function RequestPage() {
  const { id } = useParams<{ id: string }>();
  const request = useQuery({
    queryKey: ["request", id],
    queryFn: () => data(api.GET("/admin/v1/requests/{id}", { params: { path: { id } } })),
  });

  const back = (
    <Link href="/logs" className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
      <ArrowLeftIcon className="size-4" /> Request log
    </Link>
  );
  if (request.error)
    return (
      <>
        {back}
        <ErrorState error={request.error} retry={() => request.refetch()} />
      </>
    );
  if (request.isPending)
    return (
      <>
        {back}
        <Skeleton className="h-96" />
      </>
    );

  const r = request.data;
  const parts = costParts(r.cost_breakdown);
  const guardrails = guardrailOutcomes(r.guardrails);
  const bodiesKept = r.request_body != null || r.response_body != null;
  const firstToken = firstTokenMs(r);

  return (
    <>
      {back}
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="space-y-1">
          <h1 className="text-2xl font-semibold tracking-tight">{r.requested_model ?? r.model_group ?? "A request"}</h1>
          <p className="text-sm text-muted-foreground">
            {dateTime(r.started_at)} · {r.call_type}
            {r.stream ? " · streamed" : ""}
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <Outcome r={r} />
          <CopyButton value={r.request_id} label="Copy the request's ID" />
        </div>
      </div>

      {(r.error_code || r.error_message) && (
        <Card className="border-destructive/40">
          <CardHeader>
            <CardTitle>What went wrong</CardTitle>
          </CardHeader>
          <CardContent>
            <Facts>
              <Fact label="Code">{r.error_code && <span className="font-mono">{r.error_code}</span>}</Fact>
              <Fact label="Message">{r.error_message ?? <span className="text-muted-foreground">Not kept: the gateway keeps error messages only when set to.</span>}</Fact>
            </Facts>
          </CardContent>
        </Card>
      )}

      <div className="grid gap-4 lg:grid-cols-2">
        <Card>
          <CardHeader>
            <CardTitle>What answered</CardTitle>
          </CardHeader>
          <CardContent>
            <Facts>
              <Fact label="Asked for">{r.requested_model}</Fact>
              <Fact label="Model">{r.model_group}</Fact>
              <Fact label="Deployment">{r.deployment_id}</Fact>
              <Fact label="Provider">{r.provider && `${r.provider}${r.upstream_model ? ` · ${r.upstream_model}` : ""}`}</Fact>
              <Fact label="Tries">{r.attempts}</Fact>
              <Fact label="Fell back to">{r.fallbacks.length ? r.fallbacks.join(" → ") : "Nothing"}</Fact>
              <Fact label="Cache">{r.cache_hit ? `Answered from the cache, saving ${count(r.saved_tokens)} tokens${r.saved_cost ? ` and ${money(r.saved_cost)}` : ""}` : "Not from the cache"}</Fact>
            </Facts>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>Who sent it</CardTitle>
          </CardHeader>
          <CardContent>
            <Facts>
              <Fact label="Key">{r.api_key_id && <Named kind="key" id={r.api_key_id} href={`/keys/${r.api_key_id}`} />}</Fact>
              <Fact label="Person">{r.user_id && <Named kind="user" id={r.user_id} href={`/users/${r.user_id}`} />}</Fact>
              <Fact label="Team">{r.team_id && <Named kind="team" id={r.team_id} href={`/teams/${r.team_id}`} />}</Fact>
              <Fact label="Project">{r.project_id && <Named kind="project" id={r.project_id} />}</Fact>
              <Fact label="Organization">{r.organization_id && <Named kind="organization" id={r.organization_id} href={`/organizations/${r.organization_id}`} />}</Fact>
              <Fact label="Customer">{r.end_user}</Fact>
              <Fact label="From">{r.client_ip}</Fact>
              <Fact label="Session">
                {r.session_id && (
                  <Link href={`/logs/sessions/${encodeURIComponent(r.session_id)}`} className="font-mono underline-offset-4 hover:underline">
                    {r.session_id}
                  </Link>
                )}
              </Fact>
              <Fact label="Tags">
                {r.tags.length > 0 && (
                  <span className="flex flex-wrap gap-1">
                    {r.tags.map((t) => (
                      <Link key={t} href={`/logs?tag=${encodeURIComponent(t)}`}>
                        <Badge variant="outline">{t}</Badge>
                      </Link>
                    ))}
                  </span>
                )}
              </Fact>
              <Fact label="Trace">{r.trace_id && <span className="font-mono text-xs">{r.trace_id}</span>}</Fact>
            </Facts>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>Time</CardTitle>
          </CardHeader>
          <CardContent>
            <Facts>
              <Fact label="Took">{millis(durationMs(r))}</Fact>
              <Fact label="First token after">{firstToken == null ? "—" : millis(firstToken)}</Fact>
              <Fact label="Started">{dateTime(r.started_at)}</Fact>
              <Fact label="Ended">{dateTime(r.ended_at)}</Fact>
            </Facts>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>Tokens and cost</CardTitle>
            {r.usage_estimated && <CardDescription>Tokens are estimated: the provider did not report them.</CardDescription>}
          </CardHeader>
          <CardContent>
            <Facts>
              <Fact label="Input">{count(r.prompt_tokens)}</Fact>
              <Fact label="Output">{count(r.completion_tokens)}</Fact>
              {r.reasoning_tokens > 0 && <Fact label="Reasoning">{count(r.reasoning_tokens)}</Fact>}
              {r.cache_read_tokens > 0 && (
                <Fact label="Read from cache">
                  {count(r.cache_read_tokens)}
                  {promptCacheSaved(r.cost_breakdown) > 0 && ` · saving ${money(promptCacheSaved(r.cost_breakdown))}`}
                </Fact>
              )}
              {r.cache_write_tokens > 0 && <Fact label="Written to cache">{count(r.cache_write_tokens)}</Fact>}
              <Fact label="Cost">{r.cost == null ? <span className="text-muted-foreground">Unknown: the model has no price</span> : <span className="font-medium">{money(r.cost)}</span>}</Fact>
              {parts.map((p) => (
                <Fact key={p.label} label={`· ${p.label}`}>
                  {money(p.amount)}
                </Fact>
              ))}
            </Facts>
          </CardContent>
        </Card>
      </div>

      {guardrails.length > 0 && (
        <Card>
          <CardHeader>
            <CardTitle>Guardrails</CardTitle>
          </CardHeader>
          <CardContent>
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Guardrail</TableHead>
                  <TableHead>When</TableHead>
                  <TableHead>Result</TableHead>
                  <TableHead className="text-right">Took</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {guardrails.map((g, i) => (
                  <TableRow key={`${g.guardrail}-${g.phase}-${i}`}>
                    <TableCell className="font-medium">{g.guardrail}</TableCell>
                    <TableCell>{PHASES[g.phase] ?? g.phase}</TableCell>
                    <TableCell>
                      <Badge variant={g.result === "blocked" || g.result === "failed" ? "destructive" : g.result === "masked" ? "warning" : "secondary"}>{g.result}</Badge>
                      {g.let_through !== undefined && <span className="ml-2 text-xs text-muted-foreground">{g.let_through ? "the request went on" : "the request stopped"}</span>}
                      {g.cached && <span className="ml-2 text-xs text-muted-foreground">remembered</span>}
                      {g.reason && <div className="mt-1 text-xs text-muted-foreground">{g.reason}</div>}
                    </TableCell>
                    <TableCell className="text-right tabular-nums">{millis(g.ms)}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </CardContent>
        </Card>
      )}

      <Card>
        <CardHeader>
          <CardTitle>What was sent and answered</CardTitle>
          {!bodiesKept && (
            <CardDescription>
              Not shown: either the gateway does not keep them for this request, or reading them needs the permission to read request bodies where it was made.
            </CardDescription>
          )}
        </CardHeader>
        {bodiesKept && (
          <CardContent className="grid gap-4">
            {r.request_body != null && <Body title="Request" value={r.request_body} />}
            {r.response_body != null && <Body title="Response" value={r.response_body} />}
          </CardContent>
        )}
      </Card>
    </>
  );
}
