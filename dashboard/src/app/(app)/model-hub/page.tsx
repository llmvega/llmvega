"use client";

import { useQuery } from "@tanstack/react-query";
import { ExternalLinkIcon } from "lucide-react";
import Link from "next/link";
import { HubTable } from "@/components/hub/hub-table";
import { ErrorState, PageHeader } from "@/components/states";
import { Button } from "@/components/ui/button";
import { Skeleton } from "@/components/ui/skeleton";
import { api, data } from "@/lib/api/client";
import type { Hub } from "@/lib/hub";

export default function ModelHubPage() {
  const hub = useQuery({
    queryKey: ["model-hub"],
    queryFn: async () => (await data(api.GET("/admin/v1/model_hub"))) as unknown as Hub,
  });
  return (
    <div className="space-y-6">
      <PageHeader
        title="Model hub"
        description="Every model you can ask this gateway for, with what it can do and what it costs."
        actions={
          hub.data?.public && (
            <Button variant="outline" asChild>
              <Link href="/hub" target="_blank">
                <ExternalLinkIcon /> The public page
              </Link>
            </Button>
          )
        }
      />
      {hub.error ? (
        <ErrorState error={hub.error} retry={() => hub.refetch()} />
      ) : !hub.data ? (
        <Skeleton className="h-64" />
      ) : (
        <>
          <p className="text-sm text-muted-foreground">
            {hub.data.public
              ? "Anyone can see this catalogue at /hub, without the models the configuration hides, and without tags or deployments."
              : "Only people signed in see this. Set model_hub.public in the configuration file to publish it at /hub."}
          </p>
          <HubTable models={hub.data.data} detailed />
        </>
      )}
    </div>
  );
}
