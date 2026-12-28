import { describe, expect, it } from "vitest";
import { curlOf, describeChange, readRequest, sampleRequest, withModel } from "./debugger";

describe("request debugger", () => {
  it("reads a request, and says what is missing", () => {
    expect(readRequest(sampleRequest("gpt")).request?.model).toBe("gpt");
    expect(readRequest("{").error).toMatch(/^Not JSON/);
    expect(readRequest("[]").error).toMatch(/JSON object/);
    expect(readRequest('{"messages": []}').error).toMatch(/model/);
    expect(readRequest('{"model": "gpt"}').error).toMatch(/messages/);
  });

  it("changes the model and keeps the rest", () => {
    const text = '{"model":"a","messages":[{"role":"user","content":"x"}],"top_p":0.5}';
    expect(JSON.parse(withModel(text, "b"))).toEqual({ model: "b", messages: [{ role: "user", content: "x" }], top_p: 0.5 });
    expect(JSON.parse(withModel("not json", "b")).model).toBe("b");
  });

  it("explains what was changed for the provider", () => {
    expect(describeChange("json_schema_via_forced_tool", "emulated")).toMatch(/forced tool/);
    expect(describeChange("logit_bias", "dropped")).toBe("`logit_bias` is not supported by this provider, so it is left out.");
  });

  it("writes a curl command, quoting what needs it", () => {
    const cmd = curlOf({
      deployment: "a",
      provider: "openai",
      model: "m",
      method: "POST",
      url: "https://api.example.com/v1/chat/completions",
      headers: [["authorization", "(hidden)"]],
      body: { content: "it's" },
      dropped: [],
      emulated: [],
    });
    expect(cmd).toBe(
      "curl -X POST 'https://api.example.com/v1/chat/completions' \\\n  -H 'authorization: (hidden)' \\\n  -d '{\"content\":\"it'\\''s\"}'",
    );
    expect(curlOf({ deployment: "a", provider: "x", model: "m", headers: [], dropped: [], emulated: [], error: "no" })).toBeUndefined();
  });
});
