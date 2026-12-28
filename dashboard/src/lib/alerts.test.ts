import { describe, expect, it } from "vitest";
import { describeKinds, describeRepeat, describeTargets, EMPTY_RULE, isWebhookUrl, ruleBody, ruleForm, ruleName, ruleProblems, type AlertRule } from "./alerts";

const rule: AlertRule = { id: "r1", name: "on-call", enabled: true, emails: ["a@example.com"], kinds: ["deployment_down"], repeat_after_mins: 120, source: "api" };

describe("alert rules", () => {
  it("checks a rule as the gateway would", () => {
    expect(ruleProblems(EMPTY_RULE)).toMatchObject({ name: expect.any(String), emails: "At least one address, or a webhook." });
    expect(ruleProblems({ ...EMPTY_RULE, name: "x", emails: ["not-an-address"] })).toEqual({ emails: "not-an-address is not an email address." });
    expect(ruleProblems({ ...EMPTY_RULE, name: "x", emails: ["a@b.co"], repeat_after_mins: "0" })).toHaveProperty("repeat_after_mins");
    expect(ruleProblems({ ...EMPTY_RULE, name: "x", emails: ["a@b.co"], repeat_after_mins: "10081" })).toHaveProperty("repeat_after_mins");
    expect(ruleProblems({ ...EMPTY_RULE, name: "x", emails: Array.from({ length: 51 }, (_, i) => `a${i}@b.co`) })).toEqual({ emails: "At most 50 addresses." });
    expect(ruleProblems(ruleForm(rule))).toEqual({});
  });

  it("takes webhooks in place of addresses, and keeps the ones a rule has unless replaced", () => {
    const slack = { url: "https://hooks.slack.com/services/T/B/x", format: "slack" as const };
    const hook = { ...EMPTY_RULE, name: "x", webhooks: [slack] };
    expect(ruleProblems(hook)).toEqual({});
    expect(ruleProblems(hook, false)).toEqual({});
    expect(ruleProblems({ ...hook, emails: ["a@b.co"] }, false)).toHaveProperty("emails");
    expect(ruleProblems({ ...EMPTY_RULE, name: "x" }, false)).toEqual({ emails: "Add a webhook: this gateway cannot send email." });
    expect(ruleProblems({ ...hook, webhooks: [{ url: "http://example.com/x", format: "json" }] })).toEqual({ webhooks: "A webhook's address must start with https://." });
    expect(ruleProblems({ ...hook, webhooks: Array.from({ length: 11 }, () => slack) })).toEqual({ webhooks: "At most 10 webhooks." });
    expect(isWebhookUrl("http://localhost:9000/hook")).toBe(true);
    expect(isWebhookUrl("http://localhost.evil.com/")).toBe(false);

    const stored: AlertRule = { ...rule, emails: [], webhooks: [{ format: "teams", host: "example.webhook.office.com" }] };
    const kept = ruleForm(stored);
    expect(kept).toMatchObject({ replace_webhooks: false, kept_webhooks: 1 });
    expect(ruleProblems(kept)).toEqual({});
    expect(ruleBody(kept)).not.toHaveProperty("webhooks");
    expect(ruleBody(hook)).toMatchObject({ webhooks: [{ url: "https://hooks.slack.com/services/T/B/x", format: "slack" }] });
    expect(ruleProblems({ ...kept, replace_webhooks: true })).toHaveProperty("emails");
    expect(describeTargets(stored)).toBe("Teams webhook (example.webhook.office.com)");
  });

  it("round-trips a rule, sorting its kinds", () => {
    const f = { ...ruleForm(rule), kinds: ["service_down", "budget_exhausted"] };
    expect(ruleBody(f)).toEqual({ name: "on-call", enabled: true, emails: ["a@example.com"], webhooks: [], kinds: ["budget_exhausted", "service_down"], repeat_after_mins: 120 });
  });

  it("says what a rule is about and how often", () => {
    expect(describeKinds([])).toBe("Everything");
    expect(describeKinds(["deployment_down", "daily_report"])).toBe("Deployment taken out of rotation, Daily report of spend and requests");
    expect(describeRepeat(60)).toBe("hourly");
    expect(describeRepeat(180)).toBe("every 3 hours");
    expect(describeRepeat(1440)).toBe("daily");
    expect(describeRepeat(45)).toBe("every 45 minutes");
    expect(ruleName("r1", [rule])).toBe("on-call");
    expect(ruleName("file-budgets", [rule])).toBe("budgets");
    expect(ruleName("0193", [rule])).toBe("a removed rule");
  });
});
