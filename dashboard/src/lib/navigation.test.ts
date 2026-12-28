import { safeReturnTo } from "./navigation";

describe("where sign-in returns to", () => {
  it("is a path on this site", () => {
    expect(safeReturnTo("/keys/123?tab=spend")).toBe("/keys/123?tab=spend");
  });

  it("is never another site, however it is written", () => {
    for (const bad of ["https://evil.test", "//evil.test", "/\\evil.test", "javascript:alert(1)", "/ok\r\nLocation: x", "", null]) {
      expect(safeReturnTo(bad)).toBe("/");
    }
  });

  it("is never a sign-in page, which would loop", () => {
    expect(safeReturnTo("/login")).toBe("/");
    expect(safeReturnTo("/login?return_to=/keys")).toBe("/");
    expect(safeReturnTo("/accept-invitation?token=x")).toBe("/");
    expect(safeReturnTo("/logins-report")).toBe("/logins-report");
  });
});
