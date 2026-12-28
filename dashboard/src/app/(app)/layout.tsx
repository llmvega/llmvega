"use client";

import type { ReactNode } from "react";
import { AppShell } from "@/components/shell/app-shell";
import { Skeleton } from "@/components/ui/skeleton";
import { SessionProvider } from "@/lib/api/session";

function Loading() {
  return (
    <div className="flex min-h-svh">
      <div className="hidden w-56 border-r md:block" />
      <div className="flex-1 space-y-4 p-6">
        <Skeleton className="h-8 w-48" />
        <Skeleton className="h-32" />
        <Skeleton className="h-64" />
      </div>
    </div>
  );
}

export default function SignedInLayout({ children }: { children: ReactNode }) {
  return (
    <SessionProvider fallback={<Loading />}>
      <AppShell>{children}</AppShell>
    </SessionProvider>
  );
}
