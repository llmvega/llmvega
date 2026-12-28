import type { Schemas } from "@/lib/api/client";

export type ApiKey = Schemas["ApiKey"];
export type KeyStatus = "active" | "blocked" | "expired" | "deleted";

export function statusOf(key: ApiKey, now = Date.now()): KeyStatus {
  if (key.deleted_at) return "deleted";
  if (key.blocked) return "blocked";
  if (key.expires_at && new Date(key.expires_at).getTime() <= now) return "expired";
  return "active";
}

export const STATUS_BADGE: Record<KeyStatus, { label: string; variant: "success" | "destructive" | "warning" | "secondary" }> = {
  active: { label: "Active", variant: "success" },
  blocked: { label: "Blocked", variant: "destructive" },
  expired: { label: "Expired", variant: "warning" },
  deleted: { label: "Deleted", variant: "secondary" },
};

/** How a key is shown when its secret is not: its prefix and last four characters. */
export function masked(key: Pick<ApiKey, "key_prefix" | "key_last4">) {
  return `${key.key_prefix}…${key.key_last4}`;
}

export function displayName(key: ApiKey) {
  return key.name || masked(key);
}
