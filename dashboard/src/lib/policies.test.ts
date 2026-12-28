import { describe, expect, it } from "vitest";
import { describeConditions, describeReason, sameVersion, tidy } from "./policies";

describe("policies", () => {
  it("says when a policy applies", () => {
    expect(describeConditions({})).toBe("Any request");
    expect(describeConditions({ models: ["gpt-*"], tags: ["public", "beta"], call_types: ["chat", "embedding"] })).toBe(
      "Requests for gpt-*, tagged public or beta, Chat, Embeddings only",
    );
  });

  it("says why a guardrail applies", () => {
    const names = (type: string, id: string) => (type === "team" ? "Research" : id);
    expect(describeReason({ guardrail: "pii", source: "policy", policy: "base", version: 3, target_type: "team", target_id: "t1" }, names)).toBe(
      "Policy base (version 3), attached to the team Research",
    );
    expect(describeReason({ guardrail: "pii", source: "policy", policy: "all", version: 1, target_type: "instance", target_id: "*" })).toBe(
      "Policy all (version 1), attached to every request",
    );
    expect(describeReason({ guardrail: "pii", source: "attachment", target_type: "tag", target_id: "public" })).toBe("Attached to the tag public");
    expect(describeReason({ guardrail: "pii", source: "default_on" })).toBe("On for every request");
  });

  it("compares versions by what they hold, not by order", () => {
    const a = { guardrails: ["a", "b"], exempt: [], conditions: { models: ["x"] } };
    expect(sameVersion(a, { guardrails: ["b", "a"], exempt: [], conditions: { models: ["x"] } })).toBe(true);
    expect(sameVersion(a, { ...a, conditions: {} })).toBe(false);
    expect(tidy([" a", "a", "", "b "])).toEqual(["a", "b"]);
  });
});
