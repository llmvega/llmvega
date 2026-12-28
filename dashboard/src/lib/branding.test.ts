import { describe, expect, it } from "vitest";
import { brandingBody, brandingProblems, brandingVariables, brandName, colourWarning, contrast, logoFileProblem, readableOn } from "./branding";

describe("branding", () => {
  it("names the dashboard as set, or LLMVega", () => {
    expect(brandName(undefined)).toBe("LLMVega");
    expect(brandName({ name: "  " })).toBe("LLMVega");
    expect(brandName({ name: "Acme AI" })).toBe("Acme AI");
  });

  it("checks what is typed and chosen", () => {
    expect(brandingProblems({ name: "Acme", primary_color: "#0A7D4F", logo: "data:image/png;base64,AAAA" })).toEqual({});
    expect(brandingProblems({ name: "x".repeat(61) }).name).toBe("At most 60 characters.");
    expect(brandingProblems({ primary_color: "green" }).primary_color).toBe("A colour as #rrggbb.");
    expect(brandingProblems({ logo: "data:image/svg+xml;base64,AAAA" }).logo).toBe("A PNG, JPEG or WebP image.");
    expect(logoFileProblem({ type: "image/svg+xml", size: 10 })).toBe("Choose a PNG, JPEG or WebP image.");
    expect(logoFileProblem({ type: "image/png", size: 300 * 1024 })).toBe("At most 256 KB.");
    expect(logoFileProblem({ type: "image/webp", size: 1000 })).toBeUndefined();
  });

  it("leaves out what is empty, so it keeps the default", () => {
    expect(brandingBody({ name: " ", logo: "", primary_color: "" })).toEqual({});
    expect(brandingBody({ name: " Acme ", primary_color: "#0A7D4F" })).toEqual({ name: "Acme", primary_color: "#0a7d4f" });
  });

  it("puts white or black text on the colour, whichever reads better", () => {
    expect(contrast("#ffffff", "#000000")).toBeCloseTo(21, 0);
    expect(contrast("#777777", "#777777")).toBe(1);
    expect(readableOn("#0a7d4f")).toBe("#ffffff");
    expect(readableOn("#ffd400")).toBe("#000000");
    expect(brandingVariables(undefined)).toEqual({});
    expect(brandingVariables({ primary_color: "bad" })).toEqual({});
    expect(brandingVariables({ primary_color: "#ffd400" })).toMatchObject({ "--primary": "#ffd400", "--primary-foreground": "#000000", "--ring": "#ffd400" });
  });

  it("warns of a colour hard to see on either theme", () => {
    expect(colourWarning("#0a7d4f")).toBeUndefined();
    expect(colourWarning("#ffd400")).toMatch(/light theme/);
    expect(colourWarning("#111111")).toMatch(/dark theme/);
  });
});
