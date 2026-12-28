import { describe, expect, it } from "vitest";
import { groupProblems } from "./access-groups";

describe("access groups", () => {
  const ok = { name: "everyday", description: "", models: ["gpt-4o", "openai/*"], mcpServers: ["docs"], owner: "shared" };

  it("accepts a named group of models", () => {
    expect(groupProblems(ok)).toEqual({});
    expect(groupProblems({ ...ok, models: [] })).toEqual({});
  });

  it("says what is missing or not allowed", () => {
    expect(groupProblems({ ...ok, name: "  " }).name).toBe("Name the group.");
    expect(groupProblems({ ...ok, name: "x".repeat(201) }).name).toBe("At most 200 characters.");
    expect(groupProblems({ ...ok, models: ["group:other"] }).models).toBe("A group cannot contain another group.");
    expect(groupProblems({ ...ok, models: ["a", "a"] }).models).toBe("Each model once.");
    expect(groupProblems({ ...ok, mcpServers: ["docs", "docs"] }).mcpServers).toBe("Each server once.");
    expect(groupProblems({ ...ok, owner: "" }).owner).toBe("Choose the organization it belongs to.");
  });
});
