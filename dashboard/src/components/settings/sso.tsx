"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, PencilIcon, PlusIcon, Trash2Icon } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { described, Field } from "@/components/forms/field";
import { ListInput } from "@/components/forms/list-input";
import { ErrorState } from "@/components/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { relative } from "@/lib/format";
import { emptySso, ssoBody, ssoForm, ssoProblems, type SsoForm, type SsoProvider } from "@/lib/settings";

function origin() {
  return typeof window === "undefined" ? "" : window.location.origin;
}

/** Single sign-on providers added while running; those in the configuration file are not listed. */
export function SsoProviders() {
  const { canAt } = useSession();
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const [editing, setEditing] = useState<SsoProvider | "new" | null>(null);
  const writable = canAt("roles:write", { type: "instance" });
  const list = useQuery({
    queryKey: ["sso-providers"],
    queryFn: async () => (await data(api.GET("/admin/v1/sso_providers"))) as unknown as { data: SsoProvider[] },
  });
  // What was changed while running is listed with the configuration, so that changes too.
  const refresh = () => Promise.all([queryClient.invalidateQueries({ queryKey: ["sso-providers"] }), queryClient.invalidateQueries({ queryKey: ["effective-config"] })]);

  return (
    <Card id="sso">
      <CardHeader className="flex flex-row flex-wrap items-start justify-between gap-4">
        <div className="grid gap-1.5">
          <CardTitle>Single sign-on</CardTitle>
          <CardDescription>OpenID Connect providers people can sign in with, added here. Those in the configuration file work too, and are changed there.</CardDescription>
        </div>
        {writable && (
          <Button variant="outline" onClick={() => setEditing("new")}>
            <PlusIcon /> Add a provider
          </Button>
        )}
      </CardHeader>
      <CardContent>
        {list.error ? (
          <ErrorState error={list.error} retry={() => list.refetch()} />
        ) : (list.data?.data.length ?? 0) === 0 ? (
          <p className="text-sm text-muted-foreground">None added here.</p>
        ) : (
          <Table aria-label="Single sign-on providers">
            <TableHeader>
              <TableRow>
                <TableHead>Id</TableHead>
                <TableHead>Issuer</TableHead>
                <TableHead>Sign-in address</TableHead>
                <TableHead>State</TableHead>
                <TableHead>
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {list.data!.data.map((p) => (
                <TableRow key={p.id} data-testid={`sso-${p.id}`}>
                  <TableCell className="font-mono">{p.id}</TableCell>
                  <TableCell className="max-w-64 truncate" title={p.issuer}>
                    {p.issuer}
                  </TableCell>
                  <TableCell className="font-mono text-xs text-muted-foreground">/auth/sso/{p.id}/start</TableCell>
                  <TableCell>
                    {p.enabled ? <Badge variant="secondary">On</Badge> : <Badge variant="outline">Off</Badge>}
                    <div className="text-xs text-muted-foreground">Changed {relative(p.updated_at)}</div>
                  </TableCell>
                  <TableCell className="text-right">
                    {writable && (
                      <div className="flex justify-end gap-1">
                        <Button variant="ghost" size="icon" aria-label={`Edit ${p.id}`} onClick={() => setEditing(p)}>
                          <PencilIcon />
                        </Button>
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Remove ${p.id}`}
                          onClick={() =>
                            confirm({
                              title: `Remove ${p.id}?`,
                              body: "Nobody can sign in with it any more. Accounts made through it stay, and can be given a password reset.",
                              confirm: "Remove",
                              destructive: true,
                              done: "Provider removed",
                              action: async () => {
                                await data(api.DELETE("/admin/v1/sso_providers/{id}", { params: { path: { id: p.id } } }));
                                await refresh();
                              },
                            })
                          }
                        >
                          <Trash2Icon />
                        </Button>
                      </div>
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}
      </CardContent>
      <Dialog open={editing !== null} onOpenChange={(open) => !open && setEditing(null)}>
        <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-xl">
          <DialogHeader>
            <DialogTitle>{editing === "new" ? "Add a sign-on provider" : `Edit ${editing?.id ?? ""}`}</DialogTitle>
            <DialogDescription>Whoever controls a provider can sign in as anyone it vouches for, so only add one you trust.</DialogDescription>
          </DialogHeader>
          {editing !== null && (
            <SsoFormBody
              provider={editing === "new" ? undefined : editing}
              onSaved={() => {
                setEditing(null);
                void refresh();
              }}
            />
          )}
        </DialogContent>
      </Dialog>
      {dialog}
    </Card>
  );
}

function SsoFormBody({ provider, onSaved }: { provider?: SsoProvider; onSaved: () => void }) {
  const [f, setF] = useState<SsoForm>(provider ? ssoForm(provider) : emptySso(origin()));
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const set = <K extends keyof SsoForm>(k: K, v: SsoForm[K]) =>
    setF((x) => {
      const next = { ...x, [k]: v };
      // The callback address follows the id while it still has the shape this form gave it.
      if (k === "id" && !provider && x.redirect_uri === `${origin()}/auth/sso/${x.id || "<id>"}/callback`) next.redirect_uri = `${origin()}/auth/sso/${(v as string) || "<id>"}/callback`;
      return next;
    });
  const errors = tried ? ssoProblems(f, !provider) : {};
  const text = (id: keyof SsoForm, label: string, hint?: string, disabled?: boolean) => (
    <Field id={`s-${id}`} label={label} hint={hint} error={errors[id]}>
      <Input {...described(`s-${id}`, errors[id], !!hint)} value={f[id] as string} disabled={disabled} autoComplete="off" onChange={(e) => set(id, e.target.value as never)} />
    </Field>
  );

  async function save() {
    setTried(true);
    if (Object.keys(ssoProblems(f, !provider)).length > 0) return;
    setBusy(true);
    try {
      const body = ssoBody(f, provider?.identity);
      if (provider) await data(api.PATCH("/admin/v1/sso_providers/{id}", { params: { path: { id: provider.id } }, body: body as never }));
      else await data(api.POST("/admin/v1/sso_providers", { body: { id: f.id, ...body, client_secret: f.client_secret } as never }));
      toast.success(provider ? "Provider saved" : "Provider added");
      onSaved();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not save the provider");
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
      {text("id", "Id", "Short; part of the sign-in address. It cannot change later.", !!provider)}
      {text("issuer", "Issuer", "Its discovery document is read from /.well-known/openid-configuration under it.")}
      <div className="grid gap-4 sm:grid-cols-2">
        {text("client_id", "Client id")}
        <Field id="s-client_secret" label="Client secret" hint={provider ? "Leave blank to keep the one stored. It is never shown." : "Stored encrypted, and never shown."} error={errors.client_secret}>
          <Input {...described("s-client_secret", errors.client_secret, true)} type="password" autoComplete="new-password" value={f.client_secret} onChange={(e) => set("client_secret", e.target.value)} />
        </Field>
      </div>
      {text("redirect_uri", "Callback address", "Register exactly this with the provider.")}
      <Field id="s-scopes" label="Scopes" error={errors.scopes}>
        <ListInput id="s-scopes" value={f.scopes} onChange={(v) => set("scopes", v)} invalid={!!errors.scopes} describedBy={errors.scopes ? "s-scopes-error" : undefined} />
      </Field>
      <div className="grid gap-4 sm:grid-cols-2">
        {text("email_claim", "Email claim")}
        {text("groups_claim", "Groups claim", "Groups are matched by group bindings.")}
      </div>
      <Field id="s-domains" label="Only these email domains" hint="Empty allows any." error={errors.allowed_email_domains}>
        <ListInput id="s-domains" value={f.allowed_email_domains} onChange={(v) => set("allowed_email_domains", v)} placeholder="example.com" invalid={!!errors.allowed_email_domains} describedBy={errors.allowed_email_domains ? "s-domains-error" : "s-domains-hint"} />
      </Field>
      <div className="grid gap-2">
        {(
          [
            ["auto_provision", "Make an account on first sign-in", "Otherwise the account must exist already, such as from an invitation."],
            ["trust_unverified_email", "Link accounts by unverified email", "Only for a provider that verifies every address itself."],
            ["enabled", "On", undefined],
          ] as const
        ).map(([k, label, hint]) => (
          <div key={k} className="flex items-start gap-2">
            <Checkbox id={`s-${k}`} className="mt-0.5" checked={f[k]} onCheckedChange={(v) => set(k, v === true)} aria-describedby={hint ? `s-${k}-hint` : undefined} />
            <div className="grid gap-0.5">
              <Label htmlFor={`s-${k}`} className="font-normal">
                {label}
              </Label>
              {hint && (
                <p id={`s-${k}-hint`} className="text-xs text-muted-foreground">
                  {hint}
                </p>
              )}
            </div>
          </div>
        ))}
      </div>
      <div className="flex justify-end">
        <Button type="submit" disabled={busy}>
          {busy && <LoaderCircleIcon className="animate-spin" />}
          {provider ? "Save" : "Add provider"}
        </Button>
      </div>
    </form>
  );
}
