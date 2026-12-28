import { describe, expect, it } from "vitest";
import { matchScore, opensPalette, rankCommands, step, type Command } from "./palette";

const commands: Command[] = [
  { id: "p1", label: "Keys", group: "Pages", detail: "Access" },
  { id: "p2", label: "Rate limits", group: "Pages", detail: "Usage & Cost" },
  { id: "p3", label: "Request debugger", group: "Pages", detail: "Models" },
  { id: "a1", label: "Dark theme", group: "Actions", keywords: ["appearance"] },
  { id: "r1", label: "research-team", group: "Records", detail: "Team" },
];

describe("command palette", () => {
  it("matches letters in order, best when together or at a word's start", () => {
    expect(matchScore("Keys", "")).toBe(0);
    expect(matchScore("Keys", "keys")).toBe(1000);
    expect(matchScore("Keys", "ke")!).toBeGreaterThan(matchScore("Rate limits", "li")!);
    expect(matchScore("Rate limits", "lim")!).toBeGreaterThan(matchScore("Rate limits", "imi")!);
    expect(matchScore("Rate limits", "rl")).not.toBeNull();
    expect(matchScore("Rate limits", "zz")).toBeNull();
    expect(matchScore("Rate limits", "sl")).toBeNull();
  });

  it("puts pages first, then records, then actions, and finds by keywords", () => {
    expect(rankCommands(commands, "").map((c) => c.id)).toEqual(["p1", "p2", "p3", "r1", "a1"]);
    expect(rankCommands(commands, "re").map((c) => c.id)).toEqual(["p3", "p2", "r1", "a1"]);
    expect(rankCommands(commands, "appear").map((c) => c.id)).toEqual(["a1"]);
    expect(rankCommands(commands, "nothing like it")).toEqual([]);
    expect(rankCommands(commands, "", 2)).toHaveLength(2);
  });

  it("opens with ⌘K, Ctrl+K, or / when not typing", () => {
    const key = (k: string, mods: Partial<KeyboardEvent> = {}) => ({ key: k, metaKey: false, ctrlKey: false, altKey: false, ...mods });
    expect(opensPalette(key("k", { metaKey: true }), true)).toBe(true);
    expect(opensPalette(key("K", { ctrlKey: true }), false)).toBe(true);
    expect(opensPalette(key("k"), false)).toBe(false);
    expect(opensPalette(key("/"), false)).toBe(true);
    expect(opensPalette(key("/"), true)).toBe(false);
  });

  it("moves through results and wraps round", () => {
    expect(step(0, 1, 3)).toBe(1);
    expect(step(2, 1, 3)).toBe(0);
    expect(step(0, -1, 3)).toBe(2);
    expect(step(0, 1, 0)).toBe(0);
  });
});
