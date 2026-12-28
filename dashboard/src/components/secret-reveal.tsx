"use client";

import { TriangleAlertIcon } from "lucide-react";
import { useState } from "react";
import { CopyButton } from "@/components/copy-button";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Label } from "@/components/ui/label";

/**
 * Shows a key's secret the one time the gateway gives it out. It cannot be closed by accident:
 * the person confirms they have stored it first.
 */
export function SecretReveal({
  secret,
  title,
  onDone,
  description = "This is the only time the secret is shown. Store it somewhere safe now.",
  warning = "Anyone with this secret can make requests as this key until it is rotated or deleted.",
}: {
  secret: string | null;
  title: string;
  onDone: () => void;
  description?: string;
  warning?: string;
}) {
  const [stored, setStored] = useState(false);
  const close = () => {
    setStored(false);
    onDone();
  };
  return (
    <Dialog open={secret !== null} onOpenChange={(open) => !open && stored && close()}>
      <DialogContent closable={false} onEscapeKeyDown={(e) => !stored && e.preventDefault()} onInteractOutside={(e) => e.preventDefault()}>
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>{description}</DialogDescription>
        </DialogHeader>
        <div className="flex items-center gap-2">
          <code data-testid="secret" className="min-w-0 flex-1 rounded-md border bg-muted px-3 py-2 font-mono text-sm break-all select-all">
            {secret}
          </code>
          {secret && <CopyButton value={secret} />}
        </div>
        <Alert variant="warning">
          <TriangleAlertIcon />
          <AlertDescription>{warning}</AlertDescription>
        </Alert>
        <div className="flex items-center gap-2">
          <Checkbox id="stored" checked={stored} onCheckedChange={(v) => setStored(v === true)} />
          <Label htmlFor="stored">I have stored the secret</Label>
        </div>
        <DialogFooter>
          <Button onClick={close} disabled={!stored}>
            Done
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
