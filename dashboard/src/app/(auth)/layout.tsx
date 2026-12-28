import type { ReactNode } from "react";
import { BrandMark, BrandStyle } from "@/components/shell/brand";

export default function AuthLayout({ children }: { children: ReactNode }) {
  return (
    <main className="flex min-h-svh flex-col items-center justify-center gap-6 bg-muted/40 p-6">
      <BrandStyle />
      <BrandMark size="lg" className="text-lg" />
      <div className="w-full max-w-sm">{children}</div>
    </main>
  );
}
