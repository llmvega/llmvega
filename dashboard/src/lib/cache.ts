/**
 * The response cache's settings as `/admin/v1/cache/settings` shows them, and as a form edits
 * them. What is shown has every key, token and password hidden, and saving replaces the settings
 * whole, so a form asks for each secret again rather than send back what it was shown.
 */

export const HIDDEN = "(hidden)";
export const CREDENTIALS_HIDDEN = "(credentials hidden)";

export const BACKENDS = [
  { value: "memory", label: "In memory", hint: "Each instance keeps its own. Nothing to set up; lost on restart." },
  { value: "redis", label: "Redis or Valkey", hint: "Shared by every instance." },
  { value: "disk", label: "Disk", hint: "Each instance keeps its own, on a local disk." },
  { value: "s3", label: "S3 or compatible", hint: "A bucket on AWS S3, Google Cloud Storage or another store that speaks S3." },
  { value: "azure", label: "Azure Blob Storage", hint: "A container in an Azure storage account." },
] as const;
export type Backend = (typeof BACKENDS)[number]["value"];

export const CACHEABLE_CALLS = ["chat", "completion", "embedding", "rerank", "messages", "gemini", "responses", "transcription", "moderation"] as const;

export interface CacheSettings {
  enabled: boolean;
  backend?: Backend;
  mode?: "default_on" | "default_off";
  ttl_secs?: number;
  max_ttl_secs?: number;
  call_types?: string[];
  max_entry_bytes?: number;
  max_bytes?: number;
  redis_url?: string | null;
  redis?: { mode: "standalone" | "sentinel" | "cluster"; urls: string[]; master_name?: string | null; username?: string | null; password?: string | null; tls?: boolean; ca_file?: string | null } | null;
  s3?: { bucket: string; region: string; endpoint?: string | null; path_style?: boolean; access_key_id?: string | null; secret_access_key?: string | null; session_token?: string | null; prefix?: string } | null;
  azure?: { account: string; container: string; access_key?: string | null; sas_token?: string | null; endpoint?: string | null; prefix?: string } | null;
  disk_path?: string | null;
  shared_namespace?: boolean;
  encrypt?: boolean;
  lookup_timeout_ms?: number;
}

/** As shown: the settings, with which backend is open, and where they come from. */
export interface CacheView extends CacheSettings {
  backend_name?: string;
  source: "file" | "runtime";
  updated_by?: string;
  updated_at?: string;
}

export interface CacheForm {
  enabled: boolean;
  backend: Backend;
  mode: "default_on" | "default_off";
  ttl_secs: string;
  max_ttl_secs: string;
  call_types: string[];
  max_entry_mb: string;
  max_mb: string;
  shared_namespace: boolean;
  encrypt: boolean;
  lookup_timeout_ms: string;
  disk_path: string;
  /** Redis: one address, or several for Sentinel or a cluster. */
  redis_mode: "standalone" | "sentinel" | "cluster";
  redis_urls: string[];
  redis_master_name: string;
  redis_username: string;
  redis_password: string;
  redis_tls: boolean;
  redis_ca_file: string;
  s3_bucket: string;
  s3_region: string;
  s3_endpoint: string;
  s3_path_style: boolean;
  s3_access_key_id: string;
  s3_secret_access_key: string;
  s3_session_token: string;
  s3_prefix: string;
  azure_account: string;
  azure_container: string;
  azure_access_key: string;
  azure_sas_token: string;
  azure_endpoint: string;
  azure_prefix: string;
}

const MB = 1024 * 1024;
const mb = (bytes: number | undefined, fallback: number) => String(Number(((bytes ?? fallback) / MB).toFixed(2)));

/** Whether a shown value had something hidden in it, and so must be typed again. */
export function isHidden(v: string | null | undefined): boolean {
  return !!v && (v === HIDDEN || v.includes(CREDENTIALS_HIDDEN));
}

/** A form from what is shown; hidden values start empty, to be typed again. */
export function formOf(v: CacheView): CacheForm {
  const redisUrls = v.redis?.urls?.length ? v.redis.urls : v.redis_url ? [v.redis_url] : [];
  return {
    enabled: v.enabled,
    backend: v.backend ?? "memory",
    mode: v.mode ?? "default_on",
    ttl_secs: String(v.ttl_secs ?? 3600),
    max_ttl_secs: String(v.max_ttl_secs ?? 86400),
    call_types: v.call_types ?? ["chat", "completion", "embedding", "rerank", "messages", "gemini"],
    max_entry_mb: mb(v.max_entry_bytes, 4 * MB),
    max_mb: mb(v.max_bytes, 256 * MB),
    shared_namespace: !!v.shared_namespace,
    encrypt: v.encrypt ?? true,
    lookup_timeout_ms: String(v.lookup_timeout_ms ?? 100),
    disk_path: v.disk_path ?? "",
    redis_mode: v.redis?.mode ?? "standalone",
    // One address with its credentials hidden means typing the list again whole.
    redis_urls: redisUrls.some(isHidden) ? [] : redisUrls,
    redis_master_name: v.redis?.master_name ?? "",
    redis_username: v.redis?.username ?? "",
    redis_password: "",
    redis_tls: !!v.redis?.tls,
    redis_ca_file: v.redis?.ca_file ?? "",
    s3_bucket: v.s3?.bucket ?? "",
    s3_region: v.s3?.region ?? "",
    s3_endpoint: v.s3?.endpoint ?? "",
    s3_path_style: !!v.s3?.path_style,
    s3_access_key_id: v.s3?.access_key_id ?? "",
    s3_secret_access_key: "",
    s3_session_token: "",
    s3_prefix: v.s3?.prefix ?? "",
    azure_account: v.azure?.account ?? "",
    azure_container: v.azure?.container ?? "",
    azure_access_key: "",
    azure_sas_token: "",
    azure_endpoint: v.azure?.endpoint ?? "",
    azure_prefix: v.azure?.prefix ?? "",
  };
}

/** Which secrets the shown settings had, which saving them again needs typed in. */
export function hiddenSecrets(v: CacheView): string[] {
  const out: string[] = [];
  if (v.backend === "redis") {
    const urls = v.redis?.urls?.length ? v.redis.urls : v.redis_url ? [v.redis_url] : [];
    if (urls.some(isHidden)) out.push("redis_urls");
    if (isHidden(v.redis?.password)) out.push("redis_password");
  }
  if (v.backend === "s3") {
    if (isHidden(v.s3?.secret_access_key)) out.push("s3_secret_access_key");
    if (isHidden(v.s3?.session_token)) out.push("s3_session_token");
  }
  if (v.backend === "azure" && (isHidden(v.azure?.access_key) || isHidden(v.azure?.sas_token))) out.push("azure_access_key");
  return out;
}

const WHOLE = /^\d+$/;
const DECIMAL = /^\d+(\.\d+)?$/;

/** What is wrong with a form, by field. `secrets` are those the shown settings had. */
export function problems(f: CacheForm, secrets: string[] = []): Partial<Record<keyof CacheForm, string>> {
  const out: Partial<Record<keyof CacheForm, string>> = {};
  if (!f.enabled) return out;
  if (!WHOLE.test(f.ttl_secs) || Number(f.ttl_secs) < 1) out.ttl_secs = "Seconds, above 0.";
  if (!WHOLE.test(f.max_ttl_secs) || Number(f.max_ttl_secs) < 1) out.max_ttl_secs = "Seconds, above 0.";
  else if (!out.ttl_secs && Number(f.ttl_secs) > Number(f.max_ttl_secs)) out.ttl_secs = "At most the longest allowed.";
  if (f.call_types.length === 0) out.call_types = "Choose what is cached.";
  if (!DECIMAL.test(f.max_entry_mb) || Number(f.max_entry_mb) <= 0) out.max_entry_mb = "Megabytes, above 0.";
  if ((f.backend === "memory" || f.backend === "disk") && (!DECIMAL.test(f.max_mb) || Number(f.max_mb) <= 0)) out.max_mb = "Megabytes, above 0.";
  if (!WHOLE.test(f.lookup_timeout_ms) || Number(f.lookup_timeout_ms) < 1) out.lookup_timeout_ms = "Milliseconds, above 0.";
  if (f.backend === "disk" && !f.disk_path.trim()) out.disk_path = "Where on disk.";
  if (f.backend === "redis") {
    if (f.redis_urls.some((u) => !/^rediss?:\/\//.test(u))) out.redis_urls = "redis:// or rediss:// addresses.";
    else if (f.redis_urls.length === 0 && secrets.includes("redis_urls")) out.redis_urls = "Type the address again, with its password: it is never shown.";
    if (f.redis_mode === "sentinel" && !f.redis_master_name.trim()) out.redis_master_name = "The name the sentinels know the master by.";
    if (secrets.includes("redis_password") && !f.redis_password) out.redis_password = "Type it again: it is never shown.";
  }
  if (f.backend === "s3") {
    if (!f.s3_bucket.trim()) out.s3_bucket = "The bucket.";
    if (!f.s3_region.trim()) out.s3_region = "The region.";
    if (secrets.includes("s3_secret_access_key") && !f.s3_secret_access_key) out.s3_secret_access_key = "Type it again: it is never shown.";
    if (secrets.includes("s3_session_token") && !f.s3_session_token) out.s3_session_token = "Type it again: it is never shown.";
    if (!!f.s3_access_key_id !== !!f.s3_secret_access_key) out.s3_secret_access_key = "A key ID and its secret go together.";
  }
  if (f.backend === "azure") {
    if (!f.azure_account.trim()) out.azure_account = "The storage account.";
    if (!f.azure_container.trim()) out.azure_container = "The container.";
    if (!f.azure_access_key && !f.azure_sas_token) out.azure_access_key = secrets.includes("azure_access_key") ? "Type the access key or signature again: neither is shown." : "An access key, or a shared access signature.";
  }
  return out;
}

const opt = (s: string) => (s.trim() ? s.trim() : null);

/** The settings a valid form comes to, in the configuration file's `cache` form. */
export function settingsOf(f: CacheForm): CacheSettings {
  if (!f.enabled) return { enabled: false };
  const out: CacheSettings = {
    enabled: true,
    backend: f.backend,
    mode: f.mode,
    ttl_secs: Number(f.ttl_secs),
    max_ttl_secs: Number(f.max_ttl_secs),
    call_types: f.call_types,
    max_entry_bytes: Math.round(Number(f.max_entry_mb) * MB),
    max_bytes: Math.round(Number(f.max_mb) * MB),
    shared_namespace: f.shared_namespace,
    encrypt: f.encrypt,
    lookup_timeout_ms: Number(f.lookup_timeout_ms),
  };
  if (f.backend === "disk") out.disk_path = f.disk_path.trim();
  if (f.backend === "redis" && (f.redis_urls.length || f.redis_mode !== "standalone")) {
    // Left without an address, a standalone cache uses the gateway's own `redis` server.
    out.redis = {
      mode: f.redis_mode,
      urls: f.redis_urls,
      master_name: opt(f.redis_master_name),
      username: opt(f.redis_username),
      password: f.redis_password || null,
      tls: f.redis_tls,
      ca_file: opt(f.redis_ca_file),
    };
  }
  if (f.backend === "s3") {
    out.s3 = {
      bucket: f.s3_bucket.trim(),
      region: f.s3_region.trim(),
      endpoint: opt(f.s3_endpoint),
      path_style: f.s3_path_style,
      access_key_id: opt(f.s3_access_key_id),
      secret_access_key: f.s3_secret_access_key || null,
      session_token: f.s3_session_token || null,
      prefix: f.s3_prefix.trim(),
    };
  }
  if (f.backend === "azure") {
    out.azure = {
      account: f.azure_account.trim(),
      container: f.azure_container.trim(),
      access_key: f.azure_access_key || null,
      sas_token: f.azure_sas_token || null,
      endpoint: opt(f.azure_endpoint),
      prefix: f.azure_prefix.trim(),
    };
  }
  return out;
}

/** Where the cache keeps answers, in words. */
export function describeBackend(v: Pick<CacheView, "enabled" | "backend" | "redis" | "redis_url" | "s3" | "azure" | "disk_path">): string {
  if (!v.enabled) return "Off";
  switch (v.backend) {
    case "redis": {
      const urls = v.redis?.urls?.length ? v.redis.urls : v.redis_url ? [v.redis_url] : [];
      const mode = v.redis?.mode && v.redis.mode !== "standalone" ? ` (${v.redis.mode})` : "";
      return urls.length ? `Redis at ${urls.join(", ")}${mode}` : "Redis, the gateway's own server";
    }
    case "s3":
      return `S3 bucket ${v.s3?.bucket ?? ""}${v.s3?.endpoint ? ` at ${v.s3.endpoint}` : ""}`;
    case "azure":
      return `Azure container ${v.azure?.container ?? ""} in ${v.azure?.account ?? ""}`;
    case "disk":
      return `Disk at ${v.disk_path ?? ""}`;
    default:
      return "In memory, on each instance";
  }
}
