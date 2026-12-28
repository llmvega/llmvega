/**
 * Log destinations as `/admin/v1/log_destinations` shows them, and as a form edits them. What is
 * shown has every key, token, header value and webhook path hidden, and saving replaces a
 * destination whole, so the form asks for each of those again rather than send back what it was
 * shown.
 */

export const HIDDEN = "(hidden)";
const PATH_HIDDEN = "(path hidden)";

export const KINDS = [
  { value: "webhook", label: "Webhook", hint: "JSON batches sent by POST to a URL, signed if you give a secret." },
  { value: "otlp", label: "OpenTelemetry", hint: "Log records over OTLP/HTTP to a collector." },
  { value: "s3", label: "S3 or compatible", hint: "Compressed JSON lines in a bucket on AWS S3, Google Cloud Storage or another store that speaks S3." },
  { value: "azure", label: "Azure Blob Storage", hint: "Compressed JSON lines in a container." },
  { value: "langfuse", label: "Langfuse", hint: "A trace and its generation for each request, with usage and cost." },
  { value: "langsmith", label: "LangSmith", hint: "A run for each request, in a project." },
  { value: "datadog", label: "Datadog", hint: "A structured log entry for each request, to Datadog's log intake." },
] as const;
export type Kind = (typeof KINDS)[number]["value"];
export const KIND_LABEL: Record<string, string> = Object.fromEntries(KINDS.map((k) => [k.value, k.label]));

export type OwnerType = "instance" | "organization" | "team";

export interface DestinationStatus {
  delivered: number;
  dead_lettered: number;
  failed_attempts: number;
  dropped: number;
  last_error: string | null;
  last_delivered_at: string | null;
  running: boolean;
  backlog: number | null;
}

export interface DestinationSettings {
  name: string;
  kind: Kind;
  enabled: boolean;
  include_bodies: boolean;
  redact_identities: boolean;
  webhook?: { url: string; headers?: Record<string, string>; signing_secret?: string | null } | null;
  otlp?: { endpoint: string; headers?: Record<string, string> } | null;
  s3?: { bucket: string; region: string; endpoint?: string | null; path_style?: boolean; access_key_id?: string | null; secret_access_key?: string | null; session_token?: string | null; prefix?: string } | null;
  azure?: { account: string; container: string; access_key?: string | null; sas_token?: string | null; endpoint?: string | null; prefix?: string } | null;
  langfuse?: { host?: string; public_key: string; secret_key?: string } | null;
  langsmith?: { endpoint?: string; api_key?: string; project?: string } | null;
  datadog?: { site?: string; endpoint?: string | null; api_key?: string; service?: string; tags?: string[] } | null;
}

export interface Destination {
  id: string;
  source: "file" | "runtime";
  owner_type: OwnerType;
  owner_id: string | null;
  name: string;
  kind: Kind;
  enabled: boolean;
  /** Null when this instance cannot read what was stored. */
  settings: DestinationSettings | null;
  created_by?: string;
  created_at?: string;
  updated_by?: string;
  updated_at?: string;
  status: DestinationStatus;
}

export interface Header {
  name: string;
  value: string;
}

export interface DestinationForm {
  name: string;
  kind: Kind;
  enabled: boolean;
  include_bodies: boolean;
  redact_identities: boolean;
  url: string;
  headers: Header[];
  signing_secret: string;
  endpoint: string;
  bucket: string;
  region: string;
  store_endpoint: string;
  path_style: boolean;
  access_key_id: string;
  secret_access_key: string;
  session_token: string;
  account: string;
  container: string;
  access_key: string;
  sas_token: string;
  prefix: string;
  public_key: string;
  secret_key: string;
  api_key: string;
  project: string;
  site: string;
  service: string;
  /** Comma-separated. */
  dd_tags: string;
}

export const EMPTY_FORM: DestinationForm = {
  name: "",
  kind: "webhook",
  enabled: true,
  include_bodies: false,
  redact_identities: false,
  url: "",
  headers: [],
  signing_secret: "",
  endpoint: "",
  bucket: "",
  region: "",
  store_endpoint: "",
  path_style: false,
  access_key_id: "",
  secret_access_key: "",
  session_token: "",
  account: "",
  container: "",
  access_key: "",
  sas_token: "",
  prefix: "",
  public_key: "",
  secret_key: "",
  api_key: "",
  project: "",
  site: "",
  service: "",
  dd_tags: "",
};

const shownOrBlank = (v: string | null | undefined) => (v == null || v === HIDDEN ? "" : v);

/** Fields that were set but are shown hidden, and so must be typed again to save. */
export function hiddenSecrets(view: Destination): (keyof DestinationForm)[] {
  const s = view.settings;
  if (!s) return [];
  const out: (keyof DestinationForm)[] = [];
  const hidden = (v: unknown) => v === HIDDEN;
  if (s.webhook) {
    if (s.webhook.url.includes(PATH_HIDDEN)) out.push("url");
    if (hidden(s.webhook.signing_secret)) out.push("signing_secret");
  }
  if (Object.keys(s.webhook?.headers ?? s.otlp?.headers ?? {}).length > 0) out.push("headers");
  if (s.s3) {
    if (hidden(s.s3.secret_access_key)) out.push("secret_access_key");
    if (hidden(s.s3.session_token)) out.push("session_token");
  }
  if (s.azure) {
    if (hidden(s.azure.access_key)) out.push("access_key");
    if (hidden(s.azure.sas_token)) out.push("sas_token");
  }
  if (hidden(s.langfuse?.secret_key)) out.push("secret_key");
  if (hidden(s.langsmith?.api_key) || hidden(s.datadog?.api_key)) out.push("api_key");
  return out;
}

/** The form for a destination as shown: secrets blank, headers by name only. */
export function formOf(view: Destination): DestinationForm {
  const s = view.settings;
  if (!s) return { ...EMPTY_FORM, name: view.name, kind: view.kind, enabled: view.enabled };
  const headers = Object.keys(s.webhook?.headers ?? s.otlp?.headers ?? {}).map((name) => ({ name, value: "" }));
  return {
    ...EMPTY_FORM,
    name: s.name,
    kind: s.kind,
    enabled: s.enabled,
    include_bodies: s.include_bodies,
    redact_identities: s.redact_identities,
    url: s.webhook && !s.webhook.url.includes(PATH_HIDDEN) && s.webhook.url !== HIDDEN ? s.webhook.url : "",
    headers,
    endpoint: s.otlp?.endpoint ?? s.langfuse?.host ?? s.langsmith?.endpoint ?? s.datadog?.endpoint ?? "",
    bucket: s.s3?.bucket ?? "",
    region: s.s3?.region ?? "",
    store_endpoint: s.s3?.endpoint ?? s.azure?.endpoint ?? "",
    path_style: s.s3?.path_style ?? false,
    access_key_id: shownOrBlank(s.s3?.access_key_id),
    account: s.azure?.account ?? "",
    container: s.azure?.container ?? "",
    prefix: s.s3?.prefix ?? s.azure?.prefix ?? "",
    public_key: s.langfuse?.public_key ?? "",
    project: s.langsmith?.project ?? "",
    site: s.datadog?.site ?? "",
    service: s.datadog?.service ?? "",
    dd_tags: (s.datadog?.tags ?? []).join(", "),
  };
}

const NAME = /^[A-Za-z0-9_-]{1,64}$/;

function isUrl(v: string) {
  try {
    const u = new URL(v);
    return u.protocol === "http:" || u.protocol === "https:";
  } catch {
    return false;
  }
}

/** What is wrong with the form, by field. `secrets` must be typed again. */
export function problems(f: DestinationForm, secrets: (keyof DestinationForm)[] = []): Partial<Record<keyof DestinationForm, string>> {
  const p: Partial<Record<keyof DestinationForm, string>> = {};
  const again = (k: keyof DestinationForm, filled: boolean, what: string) => {
    if (secrets.includes(k) && !filled) p[k] = `Type ${what} again: it is never shown, and saving replaces it.`;
  };
  if (!NAME.test(f.name)) p.name = "1 to 64 letters, digits, - or _.";
  if (f.kind === "webhook") {
    if (!isUrl(f.url.trim())) p.url = "An http or https URL.";
    again("url", f.url.trim() !== "", "the URL");
    again("signing_secret", f.signing_secret !== "", "the signing secret");
  }
  if (f.kind === "otlp" && !isUrl(f.endpoint.trim())) p.endpoint = "The collector's http or https base URL.";
  if (f.kind === "webhook" || f.kind === "otlp") {
    const names = f.headers.map((h) => h.name.trim().toLowerCase());
    if (f.headers.some((h) => !/^[A-Za-z0-9-]+$/.test(h.name.trim()))) p.headers = "Each header needs a name of letters, digits and -.";
    else if (new Set(names).size !== names.length) p.headers = "A header is named twice.";
    else if (f.headers.some((h) => h.value === "")) p.headers = secrets.includes("headers") ? "Type each header's value again: they are never shown." : "Each header needs a value.";
  }
  if (f.kind === "s3") {
    if (!f.bucket.trim()) p.bucket = "Required.";
    if (!f.region.trim()) p.region = "Required.";
    if (f.store_endpoint.trim() && !isUrl(f.store_endpoint.trim())) p.store_endpoint = "An http or https URL.";
    if ((f.access_key_id.trim() === "") !== (f.secret_access_key === "")) p.secret_access_key = "Give both the access key id and the secret, or neither.";
    again("secret_access_key", f.secret_access_key !== "", "the secret access key");
    again("session_token", f.session_token !== "", "the session token");
  }
  if (f.kind === "azure") {
    if (!f.account.trim()) p.account = "Required.";
    if (!f.container.trim()) p.container = "Required.";
    if (f.store_endpoint.trim() && !isUrl(f.store_endpoint.trim())) p.store_endpoint = "An http or https URL.";
    if (!f.access_key && !f.sas_token) p.access_key = "An access key or a shared access signature.";
    again("access_key", f.access_key !== "" || f.sas_token !== "", "the access key");
    again("sas_token", f.sas_token !== "" || f.access_key !== "", "the shared access signature");
  }
  const key = (k: "secret_key" | "api_key", what: string) => {
    if (secrets.includes(k)) again(k, f[k] !== "", what);
    else if (!f[k]) p[k] = "Required.";
  };
  const optionalUrl = (what: string) => {
    if (f.endpoint.trim() && !isUrl(f.endpoint.trim())) p.endpoint = `${what}: an http or https URL, or leave it empty.`;
  };
  if (f.kind === "langfuse") {
    optionalUrl("Langfuse's address");
    if (!f.public_key.trim()) p.public_key = "Required.";
    key("secret_key", "the secret key");
  }
  if (f.kind === "langsmith") {
    optionalUrl("LangSmith's API");
    key("api_key", "the API key");
    if (f.project.length > 128) p.project = "At most 128 characters.";
  }
  if (f.kind === "datadog") {
    if (f.site.trim() && !/^[A-Za-z0-9.-]+$/.test(f.site.trim())) p.site = "A host name, such as datadoghq.eu.";
    optionalUrl("The intake");
    key("api_key", "the API key");
    if (f.service.length > 100) p.service = "At most 100 characters.";
  }
  return p;
}

const opt = (v: string) => (v.trim() === "" ? undefined : v.trim());

/** The destination as the API takes it. */
export function settingsOf(f: DestinationForm): DestinationSettings {
  const headers = Object.fromEntries(f.headers.map((h) => [h.name.trim().toLowerCase(), h.value]));
  const out: DestinationSettings = {
    name: f.name.trim(),
    kind: f.kind,
    enabled: f.enabled,
    include_bodies: f.include_bodies,
    redact_identities: f.redact_identities,
  };
  if (f.kind === "webhook") out.webhook = { url: f.url.trim(), headers, ...(f.signing_secret ? { signing_secret: f.signing_secret } : {}) };
  if (f.kind === "otlp") out.otlp = { endpoint: f.endpoint.trim(), headers };
  if (f.kind === "s3")
    out.s3 = {
      bucket: f.bucket.trim(),
      region: f.region.trim(),
      endpoint: opt(f.store_endpoint),
      path_style: f.path_style,
      access_key_id: opt(f.access_key_id),
      secret_access_key: f.secret_access_key || undefined,
      session_token: f.session_token || undefined,
      prefix: f.prefix.trim(),
    };
  if (f.kind === "azure")
    out.azure = {
      account: f.account.trim(),
      container: f.container.trim(),
      access_key: f.access_key || undefined,
      sas_token: f.sas_token || undefined,
      endpoint: opt(f.store_endpoint),
      prefix: f.prefix.trim(),
    };
  if (f.kind === "langfuse") out.langfuse = { host: opt(f.endpoint), public_key: f.public_key.trim(), secret_key: f.secret_key };
  if (f.kind === "langsmith") out.langsmith = { endpoint: opt(f.endpoint), api_key: f.api_key, project: opt(f.project) };
  if (f.kind === "datadog")
    out.datadog = {
      site: opt(f.site),
      endpoint: opt(f.endpoint),
      api_key: f.api_key,
      service: opt(f.service),
      tags: f.dd_tags
        .split(",")
        .map((t) => t.trim())
        .filter(Boolean),
    };
  return JSON.parse(JSON.stringify(out)) as DestinationSettings;
}

/** Where a destination sends, as one line. */
export function describeTarget(d: Pick<Destination, "kind" | "settings">): string {
  const s = d.settings;
  if (!s) return "Settings cannot be read on this instance";
  switch (s.kind) {
    case "webhook":
      return s.webhook?.url ?? "";
    case "otlp":
      return s.otlp?.endpoint ? `${s.otlp.endpoint.replace(/\/$/, "")}/v1/logs` : "";
    case "s3":
      return s.s3 ? `s3://${s.s3.bucket}/${s.s3.prefix ?? ""}`.replace(/\/$/, "/") : "";
    case "azure":
      return s.azure ? `${s.azure.account}/${s.azure.container}/${s.azure.prefix ?? ""}` : "";
    case "langfuse":
      return s.langfuse?.host ?? "https://cloud.langfuse.com";
    case "langsmith":
      return `${s.langsmith?.endpoint ?? "https://api.smith.langchain.com"} (project ${s.langsmith?.project ?? "default"})`;
    case "datadog":
      return s.datadog?.endpoint ?? `https://http-intake.logs.${s.datadog?.site ?? "datadoghq.com"}`;
  }
}

/** How a destination is doing, as a word and a tone. */
export function health(d: Pick<Destination, "enabled" | "status">): { label: string; tone: "ok" | "warn" | "bad" | "off" } {
  if (!d.enabled) return { label: "Off", tone: "off" };
  if (!d.status.running) return { label: "Not running here", tone: "warn" };
  if (d.status.dead_lettered > 0 || (d.status.last_error && d.status.failed_attempts > 0 && !d.status.last_delivered_at)) return { label: "Failing", tone: "bad" };
  if (d.status.last_error) return { label: "Retrying", tone: "warn" };
  return { label: "Sending", tone: "ok" };
}

export interface TestResult {
  delivered: boolean;
  error?: string;
  retryable?: boolean;
}

export function describeTest(r: TestResult | { skipped: string }): string {
  if ("skipped" in r) return `Not tried: ${r.skipped}.`;
  if (r.delivered) return "Delivered: it took a made-up request marked test.";
  return `Not delivered: ${r.error ?? "no reason given"}${r.retryable ? " (it would be tried again)" : ""}.`;
}
