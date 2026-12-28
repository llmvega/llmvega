"use client";

import Link from "next/link";
import type { Schemas } from "@/lib/api/client";
import { ENTITY_LABEL, entityHref, useNames } from "@/lib/entities";

/** Who a limit or budget is on, by name, linking to their page when they have one. */
export function LimitSubject({ limit }: { limit: Pick<Schemas["RateLimit"], "entity_type" | "entity_id"> }) {
  const name = useNames(limit.entity_type, [limit.entity_id]);
  // A customer is stored with the organization that names it in front.
  const shown = limit.entity_type === "customer" ? limit.entity_id.split(":").slice(1).join(":") : name(limit.entity_id);
  const href = entityHref(limit.entity_type, limit.entity_id);
  return (
    <>
      <div className="text-xs text-muted-foreground">{ENTITY_LABEL[limit.entity_type] ?? limit.entity_type}</div>
      {href ? (
        <Link href={href} className="font-medium underline-offset-4 hover:underline">
          {shown}
        </Link>
      ) : (
        <span className="font-medium">{shown}</span>
      )}
    </>
  );
}
