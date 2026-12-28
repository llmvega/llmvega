"use client";

import { useMutation, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { described, Field } from "@/components/forms/field";
import { SecretReveal } from "@/components/secret-reveal";
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { api, data } from "@/lib/api/client";
import { durationProblem } from "@/lib/durations";
import { displayName, type ApiKey } from "./status";

export type KeyAction = "block" | "unblock" | "rotate" | "delete";

function seconds(d: string): number {
  const n = Number(d.slice(0, -1));
  return n * ({ s: 1, m: 60, h: 3600, d: 86_400, w: 604_800 } as Record<string, number>)[d.slice(-1)]!;
}

/** Confirms and carries out an action on a key, then shows a new secret if there is one. */
export function KeyActionDialog({ keyRow, action, onClose, onDeleted }: { keyRow: ApiKey | null; action: KeyAction | null; onClose: () => void; onDeleted?: () => void }) {
  const queryClient = useQueryClient();
  const [grace, setGrace] = useState("");
  const [secret, setSecret] = useState<string | null>(null);
  const graceProblem = grace ? durationProblem(grace) : undefined;

  const run = useMutation({
    mutationFn: async ({ key, action }: { key: ApiKey; action: KeyAction }) => {
      const path = { params: { path: { id: key.id } } };
      switch (action) {
        case "block":
          return data(api.POST("/admin/v1/keys/{id}:block", path));
        case "unblock":
          return data(api.POST("/admin/v1/keys/{id}:unblock", path));
        case "delete":
          return data(api.DELETE("/admin/v1/keys/{id}", path));
        case "rotate":
          return data(api.POST("/admin/v1/keys/{id}:rotate", { ...path, body: { grace_period_secs: grace ? seconds(grace) : null } }));
      }
    },
    onSuccess: (result, { key, action }) => {
      queryClient.invalidateQueries({ queryKey: ["keys"] });
      queryClient.invalidateQueries({ queryKey: ["key", key.id] });
      const name = displayName(key);
      if (action === "rotate" && result && typeof result === "object" && "key" in result && typeof result.key === "string") {
        setSecret(result.key);
      } else {
        toast.success({ block: `Blocked ${name}`, unblock: `Unblocked ${name}`, delete: `Deleted ${name}`, rotate: `Rotated ${name}` }[action]);
      }
      if (action === "delete") onDeleted?.();
      setGrace("");
      onClose();
    },
    onError: (e) => toast.error(e instanceof Error ? e.message : "That did not work."),
  });

  const name = keyRow ? displayName(keyRow) : "";
  const copy: Record<KeyAction, { title: string; body: string; confirm: string; destructive?: boolean }> = {
    block: { title: `Block ${name}?`, body: "Its requests are refused until it is unblocked. Nothing else changes.", confirm: "Block" },
    unblock: { title: `Unblock ${name}?`, body: "Its requests are accepted again.", confirm: "Unblock" },
    rotate: { title: `Rotate ${name}?`, body: "It gets a new secret, shown once. Its settings, spend and limits stay.", confirm: "Rotate" },
    delete: { title: `Delete ${name}?`, body: "Its requests are refused for good. Its usage stays in reports. This cannot be undone.", confirm: "Delete", destructive: true },
  };
  const text = action ? copy[action] : null;

  return (
    <>
      <AlertDialog open={keyRow !== null && action !== null} onOpenChange={(open) => !open && !run.isPending && onClose()}>
        {text && keyRow && action && (
          <AlertDialogContent>
            <AlertDialogHeader>
              <AlertDialogTitle>{text.title}</AlertDialogTitle>
              <AlertDialogDescription>{text.body}</AlertDialogDescription>
            </AlertDialogHeader>
            {action === "rotate" && (
              <Field id="grace" label="Keep the old secret working for" hint="Such as 1h or 1d, at most 7 days. Empty: it stops at once." error={graceProblem}>
                <Input value={grace} onChange={(e) => setGrace(e.target.value.trim())} placeholder="1d" {...described("grace", graceProblem, true)} />
              </Field>
            )}
            <AlertDialogFooter>
              <AlertDialogCancel disabled={run.isPending}>Cancel</AlertDialogCancel>
              {/* Not AlertDialogAction: it would close before the request finishes. */}
              <Button variant={text.destructive ? "destructive" : "default"} disabled={run.isPending || !!graceProblem} onClick={() => run.mutate({ key: keyRow, action })}>
                {run.isPending && <LoaderCircleIcon className="animate-spin" />} {text.confirm}
              </Button>
            </AlertDialogFooter>
          </AlertDialogContent>
        )}
      </AlertDialog>
      <SecretReveal secret={secret} title="The key's new secret" onDone={() => setSecret(null)} />
    </>
  );
}
