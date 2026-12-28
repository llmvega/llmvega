"use client";

import { useQueryClient } from "@tanstack/react-query";
import { EraserIcon } from "lucide-react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { Button } from "@/components/ui/button";
import { api, data, type Schemas } from "@/lib/api/client";
import { count } from "@/lib/format";

type Target = { user_id: string } | { end_user: string } | { key_id: string } | { organization_id: string };

/** What an erasure says it removed, in a sentence. */
export function erasedText(e: Schemas["Erased"]) {
  const parts = [`${count(e.request_logs)} request${e.request_logs === 1 ? "" : "s"}`];
  if (e.stored_responses) parts.push(`${count(e.stored_responses)} stored response${e.stored_responses === 1 ? "" : "s"}`);
  if (e.daily_totals) parts.push(`${count(e.daily_totals)} daily total${e.daily_totals === 1 ? "" : "s"}`);
  return `Erased ${parts.join(", ")}.`;
}

/** Erases whose requests these are, with what was said in them, after asking. */
export function EraseRequests({ target, label }: { target: Target; label: string }) {
  const { confirm, dialog } = useConfirm();
  const queryClient = useQueryClient();
  return (
    <>
      <Button
        variant="outline"
        onClick={() =>
          confirm({
            title: `Erase ${label}'s requests?`,
            body: "Their request records go, with what was asked and answered and any stored responses, wherever you manage them. Spend totals stay. It is recorded in the audit log, and cannot be undone. Copies already sent to log destinations or in backups are not reached.",
            confirm: "Erase",
            destructive: true,
            action: async () => {
              const erased = await data(api.POST("/admin/v1/requests:erase", { body: target }));
              toast.success(erasedText(erased));
              void queryClient.invalidateQueries({ queryKey: ["requests"] });
            },
          })
        }
      >
        <EraserIcon /> Erase their requests
      </Button>
      {dialog}
    </>
  );
}
