"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowLeftIcon } from "lucide-react";
import Link from "next/link";
import { useRouter } from "next/navigation";
import { useState } from "react";
import { toast } from "sonner";
import { Field } from "@/components/forms/field";
import { GuardrailForm } from "@/components/guardrails/guardrail-form";
import { PageHeader } from "@/components/states";
import { Card, CardContent } from "@/components/ui/card";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { bodyOf, emptyForm } from "@/lib/guardrails";

/**
 * Instance administrators add a guardrail. A team's administrators ask for one for their team,
 * which waits for an instance administrator and then applies only to the team.
 */
export default function NewGuardrailPage() {
  const router = useRouter();
  const queryClient = useQueryClient();
  const { canAt, can } = useSession();
  const admin = canAt("guardrails:write", { type: "instance" });
  const [team, setTeam] = useState("");
  const [note, setNote] = useState("");
  const teams = useQuery({
    queryKey: ["teams", "all"],
    queryFn: () => data(api.GET("/admin/v1/teams", { params: { query: { limit: "200" } } })),
    enabled: !admin && can("teams:read"),
  });
  const mine = (teams.data?.data ?? []).filter((t) => canAt("guardrails:write", { type: "team", id: t.id, org: t.organization_id }));

  return (
    <>
      <Link href="/guardrails" className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
        <ArrowLeftIcon className="size-4" /> Guardrails
      </Link>
      <PageHeader
        title={admin ? "Add a guardrail" : "Ask for a guardrail"}
        description={
          admin
            ? "Every instance uses it at once. Its credentials are kept encrypted and never shown again."
            : "For your team. An instance administrator sees it, with its credentials hidden, and approves or declines it; once approved it applies to your team's requests."
        }
      />
      <Card>
        <CardContent className="grid gap-6 pt-6">
          {!admin && (
            <div className="grid gap-4">
              <Field id="s-team" label="For the team">
                <Select value={team} onValueChange={setTeam}>
                  <SelectTrigger id="s-team">
                    <SelectValue placeholder="Choose your team" />
                  </SelectTrigger>
                  <SelectContent>
                    {mine.map((t) => (
                      <SelectItem key={t.id} value={t.id}>
                        {t.name}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </Field>
              <Field id="s-note" label="Why the team needs it" hint="For whoever decides.">
                <Textarea id="s-note" aria-describedby="s-note-hint" rows={2} value={note} onChange={(e) => setNote(e.target.value)} maxLength={2000} />
              </Field>
            </div>
          )}
          <GuardrailForm
            initial={emptyForm()}
            editing={false}
            forTeam={!admin}
            submitLabel={admin ? "Add the guardrail" : "Ask for it"}
            submit={async (f) => {
              try {
                if (admin) {
                  const made = (await data(api.POST("/admin/v1/guardrails", { body: bodyOf(f) }))) as unknown as { id: string };
                  await queryClient.invalidateQueries({ queryKey: ["guardrails"] });
                  toast.success("Guardrail added");
                  router.push(`/guardrails/${made.id}`);
                } else {
                  if (!team) return void toast.error("Choose the team it is for.");
                  await data(api.POST("/admin/v1/guardrail_submissions", { body: { team_id: team, guardrail: bodyOf(f), ...(note.trim() ? { note: note.trim() } : {}) } }));
                  await queryClient.invalidateQueries({ queryKey: ["guardrail-submissions"] });
                  toast.success("Asked: an instance administrator will decide");
                  router.push("/guardrails");
                }
              } catch (e) {
                toast.error(e instanceof Error ? e.message : "Could not send it.");
              }
            }}
          />
        </CardContent>
      </Card>
    </>
  );
}
