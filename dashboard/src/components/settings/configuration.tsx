"use client";

import { useQuery } from "@tanstack/react-query";
import { LoaderCircleIcon, SendIcon } from "lucide-react";
import Link from "next/link";
import { useState } from "react";
import { CopyButton } from "@/components/copy-button";
import { described, Field } from "@/components/forms/field";
import { ErrorState } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { isEmail } from "@/lib/alerts";
import { relative } from "@/lib/format";
import { AREAS, describeChange, toYaml, type EffectiveConfig } from "@/lib/settings";

export function useEffectiveConfig(enabled: boolean) {
  return useQuery({
    queryKey: ["effective-config"],
    queryFn: async () => (await data(api.GET("/admin/v1/config"))) as unknown as EffectiveConfig,
    enabled,
  });
}

/** Whether mail can be sent, and a test message to check it. */
export function Mail({ configured }: { configured: boolean | undefined }) {
  const { canAt } = useSession();
  const [to, setTo] = useState("");
  const [busy, setBusy] = useState(false);
  const [outcome, setOutcome] = useState<string | null>(null);
  const [tried, setTried] = useState(false);
  const error = tried && !isEmail(to) ? "An email address." : undefined;

  async function send() {
    setTried(true);
    if (!isEmail(to)) return;
    setBusy(true);
    setOutcome(null);
    try {
      const r = (await data(api.POST("/admin/v1/email/test", { body: { to: to.trim() } }))) as { sent: boolean; error?: string | null };
      setOutcome(r.sent ? `Sent to ${to.trim()}. If it does not arrive, look in its spam folder, then at the mail server.` : `Not sent: ${r.error ?? "no reason given"}.`);
    } catch (e) {
      setOutcome(e instanceof Error ? e.message : "Could not send it");
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card id="mail">
      <CardHeader>
        <CardTitle>Mail</CardTitle>
        <CardDescription>Invitations, password resets, key expiry warnings and alerts are sent by email.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4">
        {configured === false ? (
          <p className="text-sm">
            This gateway cannot send mail. Set <code>email</code> (an SMTP server) and <code>server.public_url</code> in the configuration file. Until then, invitation and reset links are shown to be passed on by hand.
          </p>
        ) : (
          <p className="text-sm">
            <Badge variant="secondary">Configured</Badge> Its server and sender are set in the configuration file.
          </p>
        )}
        {configured !== false && canAt("alerts:write", { type: "instance" }) && (
          <form
            className="flex flex-wrap items-end gap-3"
            noValidate
            onSubmit={(e) => {
              e.preventDefault();
              void send();
            }}
          >
            <div className="min-w-72 flex-1">
              <Field id="mail-to" label="Send a test message to" error={error}>
                <Input {...described("mail-to", error)} type="email" value={to} autoComplete="email" onChange={(e) => setTo(e.target.value)} />
              </Field>
            </div>
            <Button type="submit" variant="outline" disabled={busy}>
              {busy ? <LoaderCircleIcon className="animate-spin" /> : <SendIcon />} Send a test
            </Button>
          </form>
        )}
        {outcome && (
          <p role="status" className="text-sm" data-testid="mail-outcome">
            {outcome}
          </p>
        )}
      </CardContent>
    </Card>
  );
}

/** The configuration file as written, with secrets hidden, and what was changed on top of it. */
export function Configuration({ query }: { query: ReturnType<typeof useEffectiveConfig> }) {
  const yaml = query.data ? toYaml(query.data.file) : "";
  return (
    <Card id="config">
      <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-4">
        <div className="grid gap-1.5">
          <CardTitle>Configuration in effect</CardTitle>
          <CardDescription>The configuration file as written: environment and secret manager references are shown as references, and anything secret written into it is hidden.</CardDescription>
        </div>
        {yaml && <CopyButton value={yaml} label="Copy the configuration" />}
      </CardHeader>
      <CardContent className="grid gap-4">
        {query.error ? (
          <ErrorState error={query.error} retry={() => query.refetch()} />
        ) : query.isPending ? (
          <Skeleton className="h-64" />
        ) : (
          <>
            <div className="grid gap-2">
              <h3 className="text-sm font-medium">Changed while running</h3>
              {query.data!.changed_while_running.length === 0 ? (
                <p className="text-sm text-muted-foreground">Nothing: the file is the whole story.</p>
              ) : (
                <ul className="grid gap-1 text-sm" aria-label="Changed while running">
                  {query.data!.changed_while_running.map((c) => {
                    const area = AREAS[c.area] ?? { label: c.area, href: "#" };
                    return (
                      <li key={c.area} className="flex flex-wrap items-baseline gap-x-2">
                        <Link href={area.href} className="underline-offset-4 hover:underline">
                          {area.label}
                        </Link>
                        <span className="text-muted-foreground">
                          {describeChange(c)}
                          {c.updated_at && `, changed ${relative(c.updated_at)} by ${c.updated_by}`}
                        </span>
                      </li>
                    );
                  })}
                </ul>
              )}
            </div>
            <pre className="max-h-[32rem] overflow-auto rounded-md border bg-muted/40 p-3 font-mono text-xs leading-relaxed" aria-label="The configuration file" tabIndex={0}>
              {yaml}
            </pre>
          </>
        )}
      </CardContent>
    </Card>
  );
}
