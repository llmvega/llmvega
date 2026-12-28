"use client";

import { useQuery } from "@tanstack/react-query";
import { LoaderCircleIcon } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { EntityPicker, type Entity } from "@/components/entity-picker";
import { Field } from "@/components/forms/field";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { TARGET_LABEL } from "@/lib/policies";

export type TargetType = "instance" | "key" | "team" | "project" | "organization" | "model" | "tag";

const PICKED = ["key", "team", "project", "organization", "tag"] as const;

/**
 * Chooses what a guardrail or a policy applies to, and attaches it. Models, tags and the whole
 * instance are for instance administrators; keys, teams, projects and organizations for whoever
 * looks after them.
 */
export function AttachDialog({
  open,
  onOpenChange,
  title,
  description,
  types,
  attach,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  description: string;
  types: TargetType[];
  attach: (target_type: TargetType, target_id: string) => Promise<void>;
}) {
  const { can } = useSession();
  const [type, setType] = useState<TargetType>(types.includes("team") ? "team" : (types[0] ?? "team"));
  const [entity, setEntity] = useState<Entity | null>(null);
  const [model, setModel] = useState("");
  const [busy, setBusy] = useState(false);
  const models = useQuery({
    queryKey: ["models"],
    queryFn: () => data(api.GET("/admin/v1/models")),
    enabled: open && type === "model" && can("models:read"),
    retry: false,
  });
  const names = [...new Set((models.data?.data ?? []).map((m) => m.model_group))].sort();
  const target: string | null = type === "instance" ? "*" : type === "model" ? model.trim() || null : entity && entity.entity_type === type ? entity.entity_id : null;

  async function submit() {
    if (!target) return;
    setBusy(true);
    try {
      await attach(type, target);
      toast.success("Attached");
      setEntity(null);
      setModel("");
      onOpenChange(false);
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not attach it.");
    } finally {
      setBusy(false);
    }
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>{description}</DialogDescription>
        </DialogHeader>
        <div className="grid gap-4">
          <Field id="at-type" label="Attach to">
            <Select
              value={type}
              onValueChange={(v) => {
                setType(v as TargetType);
                setEntity(null);
              }}
            >
              <SelectTrigger id="at-type">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {types.map((t) => (
                  <SelectItem key={t} value={t}>
                    {TARGET_LABEL[t]}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </Field>
          {type === "instance" && <p className="text-sm text-muted-foreground">It applies to every request through this gateway, under its conditions.</p>}
          {type === "model" && (
            <Field id="at-model" label="Model" hint="A model group, as requests name it.">
              <Input id="at-model" aria-describedby="at-model-hint" list="at-model-list" value={model} onChange={(e) => setModel(e.target.value)} autoComplete="off" />
              <datalist id="at-model-list">
                {names.map((n) => (
                  <option key={n} value={n} />
                ))}
              </datalist>
            </Field>
          )}
          {(PICKED as readonly string[]).includes(type) && (
            // Keyed by kind, so that the picker starts over when the kind changes.
            <EntityPickerFor key={type} type={type as (typeof PICKED)[number]} value={entity} onChange={setEntity} />
          )}
          <div className="flex justify-end">
            <Button onClick={submit} disabled={!target || busy}>
              {busy && <LoaderCircleIcon className="animate-spin" />} Attach
            </Button>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}

/** The entity picker held to one kind, chosen above it. */
function EntityPickerFor({ type, value, onChange }: { type: (typeof PICKED)[number]; value: Entity | null; onChange: (e: Entity | null) => void }) {
  return <EntityPicker hideType types={[type]} value={value?.entity_type === type ? value : { entity_type: type, entity_id: "" }} onChange={onChange} />;
}
