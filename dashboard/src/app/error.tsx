"use client";

import { ErrorState } from "@/components/states";

export default function RootError({ error, reset }: { error: Error; reset: () => void }) {
  return (
    <main className="mx-auto max-w-xl p-6">
      <ErrorState error={error} retry={reset} title="Something went wrong" />
    </main>
  );
}
