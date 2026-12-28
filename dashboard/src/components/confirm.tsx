"use client";

import { LoaderCircleIcon } from "lucide-react";
import { useState, type ReactNode } from "react";
import { toast } from "sonner";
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

export interface ConfirmRequest {
  title: string;
  body: ReactNode;
  confirm: string;
  destructive?: boolean;
  /** Runs when confirmed. The dialog stays open, busy, until it settles; an error is shown. */
  action: () => Promise<unknown>;
  done?: string;
}

/** Asks before something that cannot be taken back, and shows what came of it. */
export function useConfirm() {
  const [request, setRequest] = useState<ConfirmRequest | null>(null);
  const [busy, setBusy] = useState(false);

  async function run() {
    if (!request) return;
    setBusy(true);
    try {
      await request.action();
      if (request.done) toast.success(request.done);
      setRequest(null);
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "That did not work.");
    } finally {
      setBusy(false);
    }
  }

  const dialog = (
    <AlertDialog open={request !== null} onOpenChange={(open) => !open && !busy && setRequest(null)}>
      {request && (
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{request.title}</AlertDialogTitle>
            <AlertDialogDescription asChild>
              <div>{request.body}</div>
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel disabled={busy}>Cancel</AlertDialogCancel>
            <Button variant={request.destructive ? "destructive" : "default"} disabled={busy} onClick={run}>
              {busy && <LoaderCircleIcon className="animate-spin" />} {request.confirm}
            </Button>
          </AlertDialogFooter>
        </AlertDialogContent>
      )}
    </AlertDialog>
  );

  return { confirm: setRequest, dialog };
}
