import { describe, expect, it } from "vitest";
import { metadataText, readMetadata } from "./tags";

describe("tags", () => {
  it("reads metadata as a JSON object, empty meaning none", () => {
    expect(readMetadata("")).toEqual({ value: {} });
    expect(readMetadata('{"owner": "search"}')).toEqual({ value: { owner: "search" } });
    expect(readMetadata("[1]").error).toMatch(/JSON object/);
    expect(readMetadata("{").error).toMatch(/^Not JSON/);
  });

  it("shows stored metadata laid out, or nothing", () => {
    expect(metadataText({})).toBe("");
    expect(metadataText(null)).toBe("");
    expect(metadataText({ a: 1 })).toBe('{\n  "a": 1\n}');
  });
});
