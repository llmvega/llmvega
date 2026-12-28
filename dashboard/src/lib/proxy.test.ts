import { afterEach, describe, expect, it, vi } from "vitest";
import { forward, forwardWithoutSession } from "./proxy";

function upstream() {
  const seen: Headers[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (_url: string, init: RequestInit) => {
      seen.push(new Headers(init.headers));
      const headers = new Headers({ "content-type": "application/json" });
      headers.append("set-cookie", "lv_session=abc; Path=/; HttpOnly");
      return new Response("{}", { status: 200, headers });
    }),
  );
  return seen;
}

const request = () =>
  new Request("http://dash.test/v1/chat/completions", {
    method: "POST",
    headers: { cookie: "lv_session=secret", "x-csrf-token": "t", authorization: "Bearer sk-key", "content-type": "application/json" },
    body: "{}",
  });

describe("proxy", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("passes the session on to the management API", async () => {
    const seen = upstream();
    const resp = await forward(request());
    expect(seen[0]!.get("cookie")).toBe("lv_session=secret");
    expect(seen[0]!.get("x-csrf-token")).toBe("t");
    expect(resp.headers.getSetCookie()).toHaveLength(1);
  });

  it("calls the model API with the key alone, never the session", async () => {
    const seen = upstream();
    const resp = await forwardWithoutSession(request());
    expect(seen[0]!.get("cookie")).toBeNull();
    expect(seen[0]!.get("x-csrf-token")).toBeNull();
    expect(seen[0]!.get("authorization")).toBe("Bearer sk-key");
    expect(resp.headers.getSetCookie()).toHaveLength(0);
  });
});
