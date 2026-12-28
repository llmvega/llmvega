import type { Metadata } from "next";
import { headers } from "next/headers";
import type { ReactNode } from "react";
import { Providers } from "@/components/providers";
import "./globals.css";

export const metadata: Metadata = {
  title: { default: "LLMVega", template: "%s · LLMVega" },
  description: "LLMVega gateway administration",
  robots: { index: false, follow: false },
};

// Reading the request's nonce (src/middleware.ts) renders every page per request, which is how
// Next.js puts the nonce on its scripts.
export default async function RootLayout({ children }: { children: ReactNode }) {
  const nonce = (await headers()).get("x-nonce") ?? undefined;
  return (
    <html lang="en" suppressHydrationWarning>
      <body>
        <Providers nonce={nonce}>{children}</Providers>
      </body>
    </html>
  );
}
