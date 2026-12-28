"use client";

import { ChartColumnIcon, HistoryIcon, ScrollTextIcon } from "lucide-react";
import Link from "next/link";
import { useSession } from "@/lib/api/session";

/**
 * Links from something's page to the requests it made, what it used and spent, and the changes
 * made to it (or, for a person, by them), for those who may read them.
 */
export function RelatedLinks({ requests, usage, audit }: { requests?: string; usage?: string; audit?: { href: string; label: string } }) {
  const { can } = useSession();
  const links = [
    requests && can("requests:read") && { href: `/logs?${requests}`, label: "Its requests", icon: ScrollTextIcon },
    usage && can("usage:read") && { href: `/usage?${usage}`, label: "Its usage", icon: ChartColumnIcon },
    audit && can("audit:read") && { href: `/audit?${audit.href}`, label: audit.label, icon: HistoryIcon },
  ].filter((l) => !!l);
  if (!links.length) return null;
  return (
    <nav aria-label="Related" className="flex flex-wrap gap-4 text-sm">
      {links.map((l) => (
        <Link key={l.href} href={l.href} className="inline-flex items-center gap-1 text-muted-foreground underline-offset-4 hover:text-foreground hover:underline">
          <l.icon className="size-4" aria-hidden /> {l.label}
        </Link>
      ))}
    </nav>
  );
}
