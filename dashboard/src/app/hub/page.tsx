"use client";

import { useQuery } from "@tanstack/react-query";
import { HubTable } from "@/components/hub/hub-table";
import { BrandMark, BrandStyle } from "@/components/shell/brand";
import { Skeleton } from "@/components/ui/skeleton";
import type { Hub } from "@/lib/hub";

class NotPublic extends Error {}

async function load(): Promise<Hub> {
  const resp = await fetch("/public/model_hub", { credentials: "omit", cache: "no-store" });
  if (resp.status === 404) throw new NotPublic();
  if (!resp.ok) throw new Error(`The gateway answered ${resp.status}.`);
  return resp.json();
}

/** The model hub for anyone, signed in or not, when the gateway publishes it. */
export default function PublicHubPage() {
  const hub = useQuery({ queryKey: ["public-model-hub"], queryFn: load, retry: (n, e) => !(e instanceof NotPublic) && n < 2 });
  return (
    <main className="mx-auto max-w-6xl space-y-6 p-6">
      <BrandStyle />
      <BrandMark />
      <header>
        <div>
          <h1 className="text-2xl font-semibold tracking-tight">Models</h1>
          <p className="text-sm text-muted-foreground">What this gateway offers, what each model can do, and what it costs.</p>
        </div>
      </header>
      {hub.error instanceof NotPublic ? (
        <p className="rounded-lg border border-dashed px-6 py-10 text-center text-sm text-muted-foreground">This gateway&apos;s models are not listed publicly.</p>
      ) : hub.error ? (
        <p role="alert" className="rounded-lg border px-6 py-10 text-center text-sm text-destructive">
          The list could not be loaded. {hub.error.message}
        </p>
      ) : !hub.data ? (
        <Skeleton className="h-64" />
      ) : (
        <HubTable models={hub.data.data} />
      )}
    </main>
  );
}
