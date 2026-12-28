"use client";

import { ErrorState } from "@/components/states";

// Anything a screen throws ends here, with a way to try again; the rest of the app keeps working.
export default function ScreenError({ error, reset }: { error: Error; reset: () => void }) {
  return (
    <div className="p-6">
      <ErrorState error={error} retry={reset} title="This page failed" />
    </div>
  );
}
