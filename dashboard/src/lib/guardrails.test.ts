import { describe, expect, it } from "vitest";
import { bodyOf, describeGuardrail, describeReach, describeTest, emptyForm, formOf, problems, type Guardrail } from "./guardrails";

describe("logging-only guardrails", () => {
  it("are built-in only", () => {
    const hook = { ...emptyForm(), name: "h", kind: "webhook" as const, url: "https://g.test/check", phases: ["logging_only" as const] };
    expect(problems(hook).phases).toBe("Only built-in checks can look at what is logged.");
    const builtin = { ...emptyForm(), name: "b", phases: ["logging_only" as const], secrets: true };
    expect(problems(builtin)).toEqual({});
    expect(bodyOf(builtin)).toMatchObject({ phases: ["logging_only"] });
  });
});

describe("guardrails", () => {
  it("says what a guardrail checks and where it applies", () => {
    expect(describeGuardrail({ kind: "builtin", builtin: { pii: { action: "mask" }, keywords: { words: ["x", "y"], action: "block" } } })).toBe(
      "Built in: personal data (6 kinds), mask; 2 words, block",
    );
    expect(describeGuardrail({ kind: "webhook", url: "https://g.test/… (path hidden)" })).toBe("Service at https://g.test/… (path hidden)");
    expect(describeReach({ default_on: true })).toBe("Every request");
    expect(describeReach({ models: ["gpt-*"] })).toBe("Requests for gpt-*");
    expect(describeReach({})).toBe("Where attached");
  });

  it("turns a built-in form into only the checks chosen", () => {
    const f = { ...emptyForm(), name: "words", pii: false, keywords: true, keyword_words: ["banana"] };
    expect(problems(f)).toEqual({});
    expect(bodyOf(f)).toEqual({
      name: "words",
      kind: "builtin",
      enabled: true,
      phases: ["pre_call"],
      default_on: false,
      models: [],
      stream_mode: "cut_off",
      builtin: { keywords: { words: ["banana"], case_sensitive: false, action: "block" } },
    });
    expect(problems({ ...f, keywords: false })).toHaveProperty("pii");
    expect(problems({ ...f, name: "has space" })).toHaveProperty("name");
  });

  it("asks for secrets again when editing a service, since they are never shown", () => {
    const shown: Guardrail = {
      id: "1",
      name: "vendor",
      source: "api",
      kind: "webhook",
      url: "https://g.test/… (path hidden)",
      headers: { authorization: "(hidden)" },
      signing_secret: "(hidden)",
    };
    const f = formOf(shown);
    expect(f.url).toBe("");
    expect(f.headers).toEqual([{ name: "authorization", value: "" }]);
    const p = problems(f);
    expect(p.url).toBeDefined();
    expect(p.headers).toBeDefined();
    expect(p.signing_secret).toBe("Type it again: it is never shown.");
    const filled = { ...f, url: "https://g.test/check", headers: [{ name: "authorization", value: "Bearer t" }], signing_secret: "0123456789abcdef" };
    expect(problems(filled)).toEqual({});
    expect(bodyOf(filled)).toMatchObject({ url: "https://g.test/check", headers: { authorization: "Bearer t" }, signing_secret: "0123456789abcdef" });
    expect(bodyOf({ ...filled, sign: false })).not.toHaveProperty("signing_secret");
  });

  it("describes what a test answered", () => {
    expect(describeTest({ verdict: { action: "allow" }, ms: 1 })).toEqual({ tone: "ok", text: "Let through." });
    expect(describeTest({ verdict: { action: "block", reason: "a word" }, ms: 1 }).text).toBe("Blocked: a word");
    expect(describeTest({ verdict: { action: "mask", texts: ["my [EMAIL]"] }, ms: 1 }).text).toBe("Masked: my [EMAIL]");
    expect(describeTest({ error: "timed out", on_error: "allow", ms: 300 }).text).toBe("It failed: timed out. Requests would go on.");
  });
});
