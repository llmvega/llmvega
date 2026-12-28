/**
 * The instance's settings page: single sign-on providers added while running, group bindings,
 * token mappings, and the configuration in effect as `/admin/v1/config` shows it.
 */

export interface SsoProvider {
  id: string;
  issuer: string;
  client_id: string;
  redirect_uri: string;
  scopes: string[];
  identity: Record<string, unknown>;
  enabled: boolean;
  created_at: string;
  updated_at: string;
}

export interface SsoForm {
  id: string;
  issuer: string;
  client_id: string;
  /** Blank on an edit keeps the stored one. */
  client_secret: string;
  redirect_uri: string;
  scopes: string[];
  enabled: boolean;
  auto_provision: boolean;
  allowed_email_domains: string[];
  email_claim: string;
  groups_claim: string;
  trust_unverified_email: boolean;
}

export function emptySso(origin: string): SsoForm {
  return {
    id: "",
    issuer: "",
    client_id: "",
    client_secret: "",
    redirect_uri: `${origin}/auth/sso/<id>/callback`,
    scopes: ["openid", "email", "profile"],
    enabled: true,
    auto_provision: false,
    allowed_email_domains: [],
    email_claim: "email",
    groups_claim: "groups",
    trust_unverified_email: false,
  };
}

export function ssoForm(p: SsoProvider): SsoForm {
  const i = p.identity as { auto_provision?: boolean; allowed_email_domains?: string[]; email_claim?: string; groups_claim?: string; trust_unverified_email?: boolean };
  return {
    id: p.id,
    issuer: p.issuer,
    client_id: p.client_id,
    client_secret: "",
    redirect_uri: p.redirect_uri,
    scopes: [...p.scopes],
    enabled: p.enabled,
    auto_provision: i.auto_provision ?? false,
    allowed_email_domains: i.allowed_email_domains ?? [],
    email_claim: i.email_claim ?? "email",
    groups_claim: i.groups_claim ?? "groups",
    trust_unverified_email: i.trust_unverified_email ?? false,
  };
}

/** As the gateway's rule: https, or plain http only to this machine. */
export function isSecureUrl(url: string): boolean {
  if (url.startsWith("https://")) return url.length > "https://".length;
  return ["http://127.0.0.1", "http://localhost", "http://[::1]"].some((local) => {
    if (!url.startsWith(local)) return false;
    const rest = url.slice(local.length);
    return rest === "" || rest.startsWith(":") || rest.startsWith("/");
  });
}

export function ssoProblems(f: SsoForm, creating: boolean): Partial<Record<keyof SsoForm, string>> {
  const p: Partial<Record<keyof SsoForm, string>> = {};
  if (!/^[A-Za-z0-9_-]{1,64}$/.test(f.id)) p.id = "1 to 64 letters, digits, - or _. It is part of the sign-in address.";
  if (!isSecureUrl(f.issuer.trim())) p.issuer = "An https URL (plain http only to this machine).";
  if (!isSecureUrl(f.redirect_uri.trim())) p.redirect_uri = "An https URL (plain http only to this machine).";
  else if (f.redirect_uri.includes("<id>")) p.redirect_uri = "Put the provider's id in place of <id>.";
  if (!f.client_id.trim()) p.client_id = "Required.";
  if (creating && !f.client_secret) p.client_secret = "Required.";
  if (f.scopes.length === 0 || !f.scopes.includes("openid")) p.scopes = "Include openid.";
  if (!f.email_claim.trim()) p.email_claim = "Required.";
  if (!f.groups_claim.trim()) p.groups_claim = "Required.";
  if (f.allowed_email_domains.some((d) => !/^[A-Za-z0-9.-]+\.[A-Za-z]{2,}$/.test(d))) p.allowed_email_domains = "Domains such as example.com.";
  return p;
}

/**
 * The provider as the API takes it. `kept` is the identity stored before, so what this form does
 * not show, such as role and team mappings from a file, is kept as it was.
 */
export function ssoBody(f: SsoForm, kept: Record<string, unknown> = {}) {
  return {
    issuer: f.issuer.trim(),
    client_id: f.client_id.trim(),
    ...(f.client_secret ? { client_secret: f.client_secret } : {}),
    redirect_uri: f.redirect_uri.trim(),
    scopes: f.scopes,
    enabled: f.enabled,
    identity: {
      ...kept,
      email_claim: f.email_claim.trim(),
      groups_claim: f.groups_claim.trim(),
      auto_provision: f.auto_provision,
      allowed_email_domains: f.allowed_email_domains,
      trust_unverified_email: f.trust_unverified_email,
    },
  };
}

export interface RuntimeChange {
  area: string;
  replaces_file: boolean;
  count: number;
  updated_by: string | null;
  updated_at: string | null;
}

export interface EffectiveConfig {
  file: unknown;
  changed_while_running: RuntimeChange[];
  email_configured: boolean;
}

export const AREAS: Record<string, { label: string; href: string }> = {
  routing: { label: "Routing settings", href: "/routing" },
  cache: { label: "Cache settings", href: "/caching" },
  prices: { label: "Price overrides", href: "/settings#prices" },
  sso_providers: { label: "Single sign-on providers", href: "/settings#sso" },
  log_destinations: { label: "Log destinations", href: "/log-destinations" },
  alert_rules: { label: "Alert rules", href: "/alerts" },
  guardrails: { label: "Guardrails", href: "/guardrails" },
};

export function describeChange(c: RuntimeChange): string {
  if (c.replaces_file) return "Replace the file's";
  return `${c.count} added to the file's`;
}

const PLAIN = /^[A-Za-z0-9_./:@${}<>()+-][A-Za-z0-9_ ./:@${}<>()+,-]*$/;

function scalar(v: unknown): string {
  if (v === null || v === undefined) return "null";
  if (typeof v === "string") {
    const reserved = /^(true|false|null|yes|no|on|off|~|-?\d+(\.\d+)?)$/i.test(v);
    return v !== "" && PLAIN.test(v) && !reserved && !v.endsWith(" ") && !v.includes(": ") && !v.includes(" #") ? v : JSON.stringify(v);
  }
  return String(v);
}

/** A configuration value written as YAML, for reading: two-space indents, block style. */
export function toYaml(v: unknown, indent = 0): string {
  const pad = " ".repeat(indent);
  if (Array.isArray(v)) {
    if (v.length === 0) return `${pad}[]`;
    return v
      .map((item) => {
        if (item !== null && typeof item === "object" && Object.keys(item).length > 0) {
          const inner = toYaml(item, indent + 2).slice(indent + 2);
          return `${pad}- ${inner}`;
        }
        return `${pad}- ${Array.isArray(item) ? "[]" : item !== null && typeof item === "object" ? "{}" : scalar(item)}`;
      })
      .join("\n");
  }
  if (v !== null && typeof v === "object") {
    const entries = Object.entries(v as Record<string, unknown>);
    if (entries.length === 0) return `${pad}{}`;
    return entries
      .map(([k, item]) => {
        const key = scalar(k);
        if (item !== null && typeof item === "object" && (Array.isArray(item) ? item.length > 0 : Object.keys(item).length > 0)) {
          return `${pad}${key}:\n${toYaml(item, Array.isArray(item) ? indent : indent + 2)}`;
        }
        return `${pad}${key}: ${Array.isArray(item) ? "[]" : item !== null && typeof item === "object" ? "{}" : scalar(item)}`;
      })
      .join("\n");
  }
  return `${pad}${scalar(v)}`;
}
