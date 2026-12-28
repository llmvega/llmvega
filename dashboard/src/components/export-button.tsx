"use client";

import { useQuery } from "@tanstack/react-query";
import { DownloadIcon, LoaderCircleIcon, TriangleAlertIcon, XIcon } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { api, data } from "@/lib/api/client";
import { count } from "@/lib/format";

/** Starts an export of what is shown, then offers the file once it is ready. */
export function ExportButton({ kind, query }: { kind: "usage" | "requests"; query: unknown }) {
  const [exportId, setExportId] = useState<string | null>(null);
  const job = useQuery({
    queryKey: ["export", exportId],
    queryFn: () => data(api.GET("/admin/v1/exports/{id}", { params: { path: { id: exportId! } } })),
    enabled: !!exportId,
    refetchInterval: (q) => (q.state.data && ["done", "failed"].includes(q.state.data.status) ? false : 1000),
  });
  async function start() {
    try {
      const made = await data(api.POST("/admin/v1/exports", { body: { kind, format: "csv", query } }));
      setExportId(made.id);
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not start the export.");
    }
  }
  if (job.data?.status === "done")
    return (
      <div className="flex items-center gap-2">
        <Button asChild>
          <a href={`/admin/v1/exports/${job.data.id}/download`} download>
            <DownloadIcon /> Download the CSV ({count(job.data.row_count)} rows)
          </a>
        </Button>
        <Button variant="ghost" size="icon" aria-label="Export again" onClick={() => setExportId(null)}>
          <XIcon />
        </Button>
      </div>
    );
  if (job.data?.status === "failed")
    return (
      <Button variant="outline" onClick={start} title={job.data.error ?? undefined}>
        <TriangleAlertIcon /> The export failed: try again
      </Button>
    );
  return (
    <Button variant="outline" onClick={start} disabled={!!exportId}>
      {exportId ? <LoaderCircleIcon className="animate-spin" /> : <DownloadIcon />} {exportId ? "Exporting…" : "Export as CSV"}
    </Button>
  );
}
