/** Alert rules (email and webhooks) as `/admin/v1/alert_rules` shows them, and what was sent for them. */

export const ALERT_KINDS = [
  { value: "budget_soft_limit", label: "Budget passed its soft limit" },
  { value: "budget_exhausted", label: "Budget used up" },
  { value: "deployment_down", label: "Deployment taken out of rotation" },
  { value: "model_group_down", label: "Every deployment of a model down" },
  { value: "failure_spike", label: "Many failed requests" },
  { value: "slow_requests", label: "Slow requests" },
  { value: "hanging_requests", label: "Requests with no answer" },
  { value: "service_down", label: "Database or routing state unreachable" },
  { value: "export_failing", label: "Log destination failing" },
  { value: "daily_report", label: "Daily report of spend and requests" },
] as const;
export type AlertKind = (typeof ALERT_KINDS)[number]["value"];
export const KIND_LABEL: Record<string, string> = Object.fromEntries(ALERT_KINDS.map((k) => [k.value, k.label]));

export const WEBHOOK_FORMATS = [
  { value: "slack", label: "Slack (also Mattermost, Rocket.Chat)" },
  { value: "teams", label: "Microsoft Teams" },
  { value: "discord", label: "Discord" },
  { value: "json", label: "JSON" },
] as const;
export type WebhookFormat = (typeof WEBHOOK_FORMATS)[number]["value"];
export const FORMAT_LABEL: Record<string, string> = { slack: "Slack", teams: "Teams", discord: "Discord", json: "JSON" };

/** A webhook as the gateway shows it: never its address. */
export interface ShownWebhook {
  format: string;
  host: string;
}

export interface WebhookEntry {
  url: string;
  format: WebhookFormat;
}

export interface AlertRule {
  id: string;
  name: string;
  enabled: boolean;
  emails: string[];
  webhooks?: ShownWebhook[];
  /** Empty means every kind. */
  kinds: string[];
  repeat_after_mins: number;
  source: "file" | "api";
  created_by?: string;
  created_at?: string;
  updated_by?: string;
  updated_at?: string;
}

export interface AlertNotification {
  id: string;
  /** A stored rule's id, or `file-<name>`. */
  rule: string;
  kind: string;
  fingerprint: string;
  resolved: boolean;
  subject: string;
  body: string;
  recipients: number;
  status: "sent" | "failed";
  error: string | null;
  created_at: string;
}

export interface RuleForm {
  name: string;
  enabled: boolean;
  emails: string[];
  /** Webhooks to set, when `replace_webhooks`; otherwise the rule keeps the ones it has. */
  webhooks: WebhookEntry[];
  replace_webhooks: boolean;
  /** How many webhooks the rule has now. */
  kept_webhooks: number;
  /** Empty means every kind. */
  kinds: string[];
  repeat_after_mins: string;
}

export const EMPTY_RULE: RuleForm = { name: "", enabled: true, emails: [], webhooks: [], replace_webhooks: true, kept_webhooks: 0, kinds: [], repeat_after_mins: "60" };

export function ruleForm(r: AlertRule): RuleForm {
  const kept = r.webhooks?.length ?? 0;
  return { name: r.name, enabled: r.enabled, emails: [...r.emails], webhooks: [], replace_webhooks: kept === 0, kept_webhooks: kept, kinds: [...r.kinds], repeat_after_mins: String(r.repeat_after_mins) };
}

const EMAIL = /^[^\s@<>]+@[^\s@<>]+\.[^\s@<>]+$/;
export const isEmail = (v: string) => EMAIL.test(v.trim());

/** An address the gateway will post to: https, or plain http only to this machine. */
export function isWebhookUrl(v: string): boolean {
  const u = v.trim();
  if (/^https:\/\/[^\s/]+/.test(u)) return true;
  return ["http://127.0.0.1", "http://localhost", "http://[::1]"].some((local) => {
    if (!u.startsWith(local)) return false;
    const rest = u.slice(local.length);
    return rest === "" || rest.startsWith(":") || rest.startsWith("/");
  });
}

/** What is wrong with a rule, by field, as the gateway would say. `mail` is whether it can send email. */
export function ruleProblems(f: RuleForm, mail = true): Partial<Record<keyof RuleForm, string>> {
  const p: Partial<Record<keyof RuleForm, string>> = {};
  if (!/^[A-Za-z0-9_-]{1,64}$/.test(f.name)) p.name = "1 to 64 letters, digits, - or _.";
  const hooks = f.replace_webhooks ? f.webhooks.length : f.kept_webhooks;
  if (f.replace_webhooks) {
    if (f.webhooks.length > 10) p.webhooks = "At most 10 webhooks.";
    else {
      const bad = f.webhooks.find((w) => !isWebhookUrl(w.url));
      if (bad) p.webhooks = bad.url.trim() === "" ? "Give each webhook its address." : "A webhook's address must start with https://.";
    }
  }
  if (f.emails.length === 0 && hooks === 0) p.emails = mail ? "At least one address, or a webhook." : "Add a webhook: this gateway cannot send email.";
  else if (f.emails.length > 0 && !mail) p.emails = "This gateway cannot send email; use webhooks.";
  else if (f.emails.length > 50) p.emails = "At most 50 addresses.";
  else {
    const bad = f.emails.find((e) => !isEmail(e));
    if (bad) p.emails = `${bad} is not an email address.`;
  }
  const mins = Number(f.repeat_after_mins);
  if (!/^\d+$/.test(f.repeat_after_mins.trim()) || mins < 1 || mins > 10080) p.repeat_after_mins = "Whole minutes, from 1 to 10080 (a week).";
  return p;
}

export function ruleBody(f: RuleForm) {
  return {
    name: f.name.trim(),
    enabled: f.enabled,
    emails: f.emails.map((e) => e.trim()),
    // Left out, the rule keeps the webhooks it has.
    ...(f.replace_webhooks ? { webhooks: f.webhooks.map((w) => ({ url: w.url.trim(), format: w.format })) } : {}),
    kinds: [...f.kinds].sort(),
    repeat_after_mins: Number(f.repeat_after_mins),
  };
}

export function describeKinds(kinds: string[]): string {
  if (kinds.length === 0) return "Everything";
  return kinds.map((k) => KIND_LABEL[k] ?? k).join(", ");
}

export function describeRepeat(mins: number): string {
  if (mins % 1440 === 0) return mins === 1440 ? "daily" : `every ${mins / 1440} days`;
  if (mins % 60 === 0) return mins === 60 ? "hourly" : `every ${mins / 60} hours`;
  return mins === 1 ? "every minute" : `every ${mins} minutes`;
}

/** Where a rule sends, in a few words. */
export function describeTargets(r: AlertRule): string {
  const parts = [...r.emails, ...(r.webhooks ?? []).map((w) => `${FORMAT_LABEL[w.format] ?? w.format} webhook (${w.host})`)];
  return parts.length === 0 ? "Nowhere" : parts.join(", ");
}

/** The rule a notification was sent for, by name when it is known. */
export function ruleName(rule: string, rules: AlertRule[]): string {
  const found = rules.find((r) => r.id === rule);
  if (found) return found.name;
  return rule.startsWith("file-") ? rule.slice(5) : "a removed rule";
}
