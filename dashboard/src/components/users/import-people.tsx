"use client";

import { LoaderCircleIcon, UploadIcon } from "lucide-react";
import { useState } from "react";
import { Field } from "@/components/forms/field";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { useOrganizations } from "@/lib/organizations";
import { chunks, readPeople, type PersonRow } from "@/lib/people-csv";

type Outcome = { ok: true; id: string } | { ok: false; detail: string };

/** Adds many accounts at once from a CSV file with `email` and `name` columns. */
export function ImportPeople({ onDone }: { onDone: () => void }) {
  const { can } = useSession();
  const orgs = useOrganizations(can("organizations:read"));
  const [text, setText] = useState("");
  const [org, setOrg] = useState("");
  const [busy, setBusy] = useState(false);
  const [outcomes, setOutcomes] = useState<Map<number, Outcome> | null>(null);
  const [failure, setFailure] = useState<string | null>(null);
  const read = text.trim() ? readPeople(text) : null;
  const ready = read && !read.error ? read.rows.filter((r) => !r.problem) : [];

  async function load(file: File | undefined) {
    if (!file) return;
    setOutcomes(null);
    setText(await file.text());
  }

  async function add() {
    setBusy(true);
    setFailure(null);
    const out = new Map<number, Outcome>();
    try {
      for (const part of chunks(ready)) {
        const answer = await data(
          api.POST("/admin/v1/users:batchCreate", {
            body: { items: part.map((r) => ({ email: r.email, name: r.name || null, organization_id: org || null })) },
          }),
        );
        for (const o of answer.results) {
          const row = part[o.index]!;
          const made = o.data as { id?: string } | null | undefined;
          out.set(row.line, o.status < 300 && made?.id ? { ok: true, id: made.id } : { ok: false, detail: o.detail || `Refused (${o.status}).` });
        }
        setOutcomes(new Map(out));
      }
    } catch (e) {
      setFailure(e instanceof Error ? e.message : "Could not add them.");
    } finally {
      setBusy(false);
      onDone();
    }
  }

  const added = outcomes ? [...outcomes.values()].filter((o) => o.ok).length : 0;
  const refused = outcomes ? outcomes.size - added : 0;
  const status = (r: PersonRow) => {
    const o = outcomes?.get(r.line);
    if (o) return o.ok ? <Badge variant="success">Added</Badge> : <span className="text-destructive">{o.detail}</span>;
    return r.problem ? <span className="text-destructive">{r.problem}</span> : <span className="text-muted-foreground">Ready</span>;
  };

  return (
    <div className="grid gap-4">
      <Field id="import-file" label="CSV file" hint="The first row names the columns: `email`, and optionally `name`. At most 1000 people.">
        <Input id="import-file" type="file" accept=".csv,text/csv" aria-describedby="import-file-hint" onChange={(e) => void load(e.target.files?.[0])} />
      </Field>
      <Field id="import-text" label="Or paste it here">
        <Textarea
          id="import-text"
          rows={4}
          className="font-mono text-xs"
          spellCheck={false}
          placeholder={"email,name\nada@example.com,Ada Lovelace"}
          value={text}
          onChange={(e) => {
            setOutcomes(null);
            setText(e.target.value);
          }}
        />
      </Field>
      {(orgs.data?.data.length ?? 0) > 0 && (
        <Field id="import-org" label="Organization" hint="Optional. Everyone in the file joins it.">
          <Select value={org || "none"} onValueChange={(v) => setOrg(v === "none" ? "" : v)}>
            <SelectTrigger id="import-org" aria-describedby="import-org-hint">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value="none">None</SelectItem>
              {orgs.data!.data.map((o) => (
                <SelectItem key={o.id} value={o.id}>
                  {o.name}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </Field>
      )}
      {read?.error && (
        <Alert variant="destructive">
          <AlertDescription>{read.error}</AlertDescription>
        </Alert>
      )}
      {failure && (
        <Alert variant="destructive">
          <AlertDescription>{failure}</AlertDescription>
        </Alert>
      )}
      {outcomes && !busy && (
        <Alert>
          <AlertDescription data-testid="import-summary">
            Added {added} {added === 1 ? "person" : "people"}
            {refused > 0 && `; ${refused} refused`}.
          </AlertDescription>
        </Alert>
      )}
      {read && !read.error && (
        <div className="max-h-72 overflow-y-auto rounded-lg border">
          <Table aria-label="People in the file">
            <TableHeader>
              <TableRow>
                <TableHead>Row</TableHead>
                <TableHead>Email</TableHead>
                <TableHead>Name</TableHead>
                <TableHead>Status</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {read.rows.map((r) => (
                <TableRow key={r.line} data-testid={`import-row-${r.line}`}>
                  <TableCell className="text-muted-foreground tabular-nums">{r.line}</TableCell>
                  <TableCell className="font-mono text-xs">{r.email || "—"}</TableCell>
                  <TableCell>{r.name || <span className="text-muted-foreground">—</span>}</TableCell>
                  <TableCell className="text-sm">{status(r)}</TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}
      <p className="text-xs text-muted-foreground">They have no password: they sign in through single sign-on, or with a reset link you give them from their page. Rows with a problem are left out.</p>
      <div className="flex justify-end">
        <Button onClick={() => void add()} disabled={busy || ready.length === 0 || outcomes !== null}>
          {busy ? <LoaderCircleIcon className="animate-spin" /> : <UploadIcon />} Add {ready.length} {ready.length === 1 ? "person" : "people"}
        </Button>
      </div>
    </div>
  );
}
