import { describe, expect, it } from "vitest";
import { describeTarget, describeTest, EMPTY_FORM, formOf, health, HIDDEN, hiddenSecrets, problems, settingsOf, type Destination } from "./logging";

const status = { delivered: 0, dead_lettered: 0, failed_attempts: 0, dropped: 0, last_error: null, last_delivered_at: null, running: true, backlog: 0 };

function shown(settings: Destination["settings"]): Destination {
  return { id: "d1", source: "runtime", owner_type: "instance", owner_id: null, name: settings?.name ?? "x", kind: settings?.kind ?? "webhook", enabled: true, settings, status };
}

describe("vendor destinations", () => {
  it("are checked, sent and shown", () => {
    const lf = { ...EMPTY_FORM, name: "lf", kind: "langfuse" as const, public_key: "pk-lf-1", secret_key: "sk" };
    expect(problems(lf)).toEqual({});
    expect(problems({ ...lf, secret_key: "" })).toEqual({ secret_key: "Required." });
    expect(problems({ ...lf, endpoint: "nope" }).endpoint).toBeDefined();
    expect(settingsOf(lf).langfuse).toEqual({ public_key: "pk-lf-1", secret_key: "sk" });
    const dd = { ...EMPTY_FORM, name: "dd", kind: "datadog" as const, api_key: "k", site: "datadoghq.eu", dd_tags: "env:prod, team:ml ," };
    expect(problems(dd)).toEqual({});
    expect(problems({ ...dd, site: "not a site" }).site).toBeDefined();
    expect(settingsOf(dd).datadog).toEqual({ site: "datadoghq.eu", api_key: "k", tags: ["env:prod", "team:ml"] });
    const ls = { ...EMPTY_FORM, name: "ls", kind: "langsmith" as const, api_key: "k", project: "gw" };
    expect(settingsOf(ls).langsmith).toEqual({ api_key: "k", project: "gw" });
    const shown = { kind: "datadog" as const, settings: { name: "dd", kind: "datadog" as const, enabled: true, include_bodies: false, redact_identities: false, datadog: { site: "datadoghq.eu", api_key: HIDDEN, tags: ["env:prod"] } } };
    expect(describeTarget(shown)).toBe("https://http-intake.logs.datadoghq.eu");
    const view = { id: "1", source: "runtime" as const, owner_type: "instance" as const, owner_id: null, name: "dd", kind: "datadog" as const, enabled: true, status: { delivered: 0, dead_lettered: 0, failed_attempts: 0, dropped: 0, last_error: null, last_delivered_at: null, running: true, backlog: 0 }, settings: shown.settings };
    expect(hiddenSecrets(view)).toEqual(["api_key"]);
    expect(formOf(view).dd_tags).toBe("env:prod");
    expect(problems(formOf(view), hiddenSecrets(view)).api_key).toContain("again");
  });
});

describe("log destinations", () => {
  it("asks for a webhook's hidden path, secret and header values again, and never sends one back", () => {
    const view = shown({
      name: "hook",
      kind: "webhook",
      enabled: true,
      include_bodies: false,
      redact_identities: true,
      webhook: { url: "https://hooks.example.com/… (path hidden)", headers: { authorization: "(hidden)" }, signing_secret: "(hidden)" },
    });
    const secrets = hiddenSecrets(view);
    expect(secrets).toEqual(["url", "signing_secret", "headers"]);
    const f = formOf(view);
    expect(f.url).toBe("");
    expect(f.headers).toEqual([{ name: "authorization", value: "" }]);
    expect(f.redact_identities).toBe(true);
    const p = problems(f, secrets);
    expect(p.url).toBeDefined();
    expect(p.signing_secret).toMatch(/again/);
    expect(p.headers).toMatch(/again/);
    const filled = { ...f, url: "https://hooks.example.com/t/abc", signing_secret: "s3cret", headers: [{ name: "Authorization", value: "Bearer x" }] };
    expect(problems(filled, secrets)).toEqual({});
    const body = settingsOf(filled);
    expect(JSON.stringify(body)).not.toContain("hidden");
    expect(body).toEqual({
      name: "hook",
      kind: "webhook",
      enabled: true,
      include_bodies: false,
      redact_identities: true,
      webhook: { url: "https://hooks.example.com/t/abc", headers: { authorization: "Bearer x" }, signing_secret: "s3cret" },
    });
  });

  it("keeps a webhook URL with nothing hidden in it", () => {
    const view = shown({ name: "h", kind: "webhook", enabled: true, include_bodies: false, redact_identities: false, webhook: { url: "https://hooks.example.com", headers: {} } });
    expect(hiddenSecrets(view)).toEqual([]);
    expect(formOf(view).url).toBe("https://hooks.example.com");
    expect(problems(formOf(view), [])).toEqual({});
  });

  it("checks each kind's settings as the gateway would", () => {
    expect(problems({ ...EMPTY_FORM, name: "bad name", url: "ftp://x" })).toMatchObject({ name: expect.any(String), url: expect.any(String) });
    expect(problems({ ...EMPTY_FORM, name: "o", kind: "otlp", endpoint: "http://collector:4318", headers: [{ name: "x-key", value: "" }] })).toEqual({ headers: "Each header needs a value." });
    expect(problems({ ...EMPTY_FORM, name: "o", kind: "otlp", endpoint: "http://collector:4318", headers: [{ name: "a", value: "1" }, { name: "A", value: "2" }] })).toEqual({ headers: "A header is named twice." });
    expect(problems({ ...EMPTY_FORM, name: "b", kind: "s3", bucket: "logs", region: "eu-west-1", access_key_id: "AKIA" })).toHaveProperty("secret_access_key");
    expect(problems({ ...EMPTY_FORM, name: "b", kind: "s3", bucket: "logs", region: "eu-west-1" })).toEqual({});
    expect(problems({ ...EMPTY_FORM, name: "z", kind: "azure", account: "acct", container: "c" })).toHaveProperty("access_key");
    expect(problems({ ...EMPTY_FORM, name: "z", kind: "azure", account: "acct", container: "c", sas_token: "sv=1" })).toEqual({});
  });

  it("sends only the chosen kind's section, without blanks", () => {
    const body = settingsOf({ ...EMPTY_FORM, name: "b", kind: "s3", bucket: " logs ", region: "eu-west-1", prefix: "gw/", url: "https://ignored" });
    expect(body).toEqual({ name: "b", kind: "s3", enabled: true, include_bodies: false, redact_identities: false, s3: { bucket: "logs", region: "eu-west-1", path_style: false, prefix: "gw/" } });
  });

  it("says where each sends and how it is doing", () => {
    expect(describeTarget({ kind: "otlp", settings: { name: "o", kind: "otlp", enabled: true, include_bodies: false, redact_identities: false, otlp: { endpoint: "http://c:4318/" } } })).toBe("http://c:4318/v1/logs");
    expect(describeTarget({ kind: "s3", settings: { name: "b", kind: "s3", enabled: true, include_bodies: false, redact_identities: false, s3: { bucket: "logs", region: "r", prefix: "gw/" } } })).toBe("s3://logs/gw/");
    expect(describeTarget({ kind: "webhook", settings: null })).toMatch(/cannot be read/);
    expect(health({ enabled: false, status }).label).toBe("Off");
    expect(health({ enabled: true, status }).label).toBe("Sending");
    expect(health({ enabled: true, status: { ...status, last_error: "503", failed_attempts: 2, last_delivered_at: "2026-11-15T00:00:00Z" } }).label).toBe("Retrying");
    expect(health({ enabled: true, status: { ...status, last_error: "503", failed_attempts: 2 } }).tone).toBe("bad");
    expect(health({ enabled: true, status: { ...status, running: false } }).tone).toBe("warn");
    expect(describeTest({ delivered: true })).toMatch(/^Delivered/);
    expect(describeTest({ delivered: false, error: "503 from the service", retryable: true })).toBe("Not delivered: 503 from the service (it would be tried again).");
    expect(describeTest({ skipped: "testing this destination needs logs:write" })).toBe("Not tried: testing this destination needs logs:write.");
  });
});
