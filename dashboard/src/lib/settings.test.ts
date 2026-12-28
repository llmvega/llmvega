import { describe, expect, it } from "vitest";
import { describeChange, emptySso, isSecureUrl, ssoBody, ssoForm, ssoProblems, toYaml, type SsoProvider } from "./settings";

describe("single sign-on providers", () => {
  it("accepts https, and plain http only to this machine, as the gateway does", () => {
    expect(isSecureUrl("https://idp.example.com")).toBe(true);
    expect(isSecureUrl("http://localhost:8080/x")).toBe(true);
    expect(isSecureUrl("http://127.0.0.1")).toBe(true);
    expect(isSecureUrl("http://localhost.evil.com")).toBe(false);
    expect(isSecureUrl("http://idp.example.com")).toBe(false);
    expect(isSecureUrl("https://")).toBe(false);
  });

  it("needs a secret only to create, and the real callback address", () => {
    const f = { ...emptySso("https://gw.example.com"), id: "okta", issuer: "https://idp.example.com", client_id: "c" };
    expect(ssoProblems(f, true)).toMatchObject({ client_secret: "Required.", redirect_uri: expect.stringMatching(/<id>/) });
    const fixed = { ...f, redirect_uri: "https://gw.example.com/auth/sso/okta/callback" };
    expect(ssoProblems(fixed, false)).toEqual({});
    expect(ssoProblems({ ...fixed, scopes: ["email"] }, false)).toHaveProperty("scopes");
    expect(ssoProblems({ ...fixed, allowed_email_domains: ["@x"] }, false)).toHaveProperty("allowed_email_domains");
  });

  it("keeps what the form does not show, and the secret unless one is typed", () => {
    const stored: SsoProvider = {
      id: "okta",
      issuer: "https://idp.example.com",
      client_id: "c",
      redirect_uri: "https://gw.example.com/auth/sso/okta/callback",
      scopes: ["openid", "email"],
      identity: { auto_provision: true, role_mappings: [{ group: "admins", role: "org_admin", scope_type: "instance" }] },
      enabled: true,
      created_at: "",
      updated_at: "",
    };
    const f = ssoForm(stored);
    expect(f.auto_provision).toBe(true);
    expect(f.email_claim).toBe("email");
    const body = ssoBody(f, stored.identity);
    expect(body).not.toHaveProperty("client_secret");
    expect(body.identity).toMatchObject({ auto_provision: true, role_mappings: [{ group: "admins" }], groups_claim: "groups" });
    expect(ssoBody({ ...f, client_secret: "new" })).toHaveProperty("client_secret", "new");
  });
});

describe("the configuration in effect", () => {
  it("writes the file back as YAML, quoting only what needs it", () => {
    const yaml = toYaml({
      server: { port: 4000, public_url: "https://gw.example.com" },
      auth: { master_key: "(hidden)", key_pepper: "${env:PEPPER}" },
      model_groups: [{ name: "gpt", deployments: [{ id: "a", api_key: "${secret:vault:openai}" }] }],
      routing: { fallbacks: [], strategy: "simple-shuffle", enabled: "yes", note: "a: b" },
      empty: {},
    });
    expect(yaml).toBe(
      [
        "server:",
        "  port: 4000",
        "  public_url: https://gw.example.com",
        "auth:",
        "  master_key: (hidden)",
        "  key_pepper: ${env:PEPPER}",
        "model_groups:",
        "- name: gpt",
        "  deployments:",
        "  - id: a",
        "    api_key: ${secret:vault:openai}",
        "routing:",
        "  fallbacks: []",
        "  strategy: simple-shuffle",
        '  enabled: "yes"',
        '  note: "a: b"',
        "empty: {}",
      ].join("\n"),
    );
  });

  it("says how a change made while running relates to the file", () => {
    expect(describeChange({ area: "routing", replaces_file: true, count: 1, updated_by: "u", updated_at: "t" })).toBe("Replace the file's");
    expect(describeChange({ area: "guardrails", replaces_file: false, count: 2, updated_by: null, updated_at: null })).toBe("2 added to the file's");
  });
});
