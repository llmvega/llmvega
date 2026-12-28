import { describe, expect, it } from "vitest";
import {
  addChunk,
  answerOf,
  chatBody,
  EMPTY_ANSWER,
  EMPTY_SETTINGS,
  embeddingSummary,
  errorText,
  imageSources,
  parseTools,
  prettyArguments,
  responsesText,
  settingsProblems,
  takeEvents,
} from "./playground";

describe("playground", () => {
  it("splits streamed events, keeping an unfinished one for later", () => {
    const { events, rest } = takeEvents('data: {"a":1}\n\ndata: [DONE]\r\n\r\ndata: {"b"');
    expect(events).toEqual(['{"a":1}', "[DONE]"]);
    expect(rest).toBe('data: {"b"');
    expect(takeEvents(": comment\n\nevent: x\ndata: y\n\n").events).toEqual(["y"]);
  });

  it("builds an answer from chunks, tool calls included", () => {
    let a = addChunk(EMPTY_ANSWER, { model: "mock-gpt", choices: [{ delta: { content: "Hel" } }] });
    a = addChunk(a, { choices: [{ delta: { content: "lo" } }] });
    a = addChunk(a, { choices: [{ delta: { tool_calls: [{ index: 0, id: "call_1", function: { name: "get_", arguments: '{"ci' } }] } }] });
    a = addChunk(a, { choices: [{ delta: { tool_calls: [{ index: 0, function: { name: "weather", arguments: 'ty":"Oslo"}' } }] } }] });
    a = addChunk(a, { choices: [{ delta: {}, finish_reason: "tool_calls" }] });
    a = addChunk(a, { choices: [], usage: { prompt_tokens: 3, completion_tokens: 2, total_tokens: 5 } });
    expect(a.content).toBe("Hello");
    expect(a.tool_calls).toEqual([{ id: "call_1", name: "get_weather", arguments: '{"city":"Oslo"}' }]);
    expect(a.finish_reason).toBe("tool_calls");
    expect(a.usage?.total_tokens).toBe(5);
    expect(a.model).toBe("mock-gpt");
    // The starting answer is never changed.
    expect(EMPTY_ANSWER.content).toBe("");
  });

  it("reads a whole answer", () => {
    const a = answerOf({
      choices: [{ message: { content: null, tool_calls: [{ id: "c", function: { name: "f", arguments: "{}" } }] }, finish_reason: "tool_calls" }],
      usage: { total_tokens: 9 },
    });
    expect(a).toMatchObject({ content: "", tool_calls: [{ id: "c", name: "f", arguments: "{}" }], finish_reason: "tool_calls" });
  });

  it("checks tools and settings", () => {
    expect(parseTools("")).toEqual({});
    expect(parseTools("{").error).toMatch(/JSON/);
    expect(parseTools("{}").error).toMatch(/array/);
    expect(parseTools('[{"type":"function","function":{}}]').error).toMatch(/Tool 1/);
    expect(parseTools('[{"type":"function","function":{"name":"f"}}]').tools).toHaveLength(1);
    expect(settingsProblems({ ...EMPTY_SETTINGS, temperature: "3", max_tokens: "0.5" })).toEqual({
      model: "Choose a model.",
      temperature: "Between 0 and 2.",
      max_tokens: "A whole number of tokens, 1 or more.",
    });
    expect(settingsProblems({ ...EMPTY_SETTINGS, model: "gpt", temperature: "0.7", max_tokens: "100" })).toEqual({});
  });

  it("sends the conversation with the system prompt first and tool turns as the API wants them", () => {
    const body = chatBody(
      { ...EMPTY_SETTINGS, model: "gpt", system: "Be brief.", temperature: "0.2", tools: '[{"type":"function","function":{"name":"f"}}]' },
      [
        { role: "user", content: "Hi" },
        { role: "assistant", content: "", tool_calls: [{ id: "c1", name: "f", arguments: "{}" }] },
        { role: "tool", content: '{"ok":true}', tool_call_id: "c1" },
      ],
    );
    expect(body).toEqual({
      model: "gpt",
      messages: [
        { role: "system", content: "Be brief." },
        { role: "user", content: "Hi" },
        { role: "assistant", content: null, tool_calls: [{ id: "c1", type: "function", function: { name: "f", arguments: "{}" } }] },
        { role: "tool", tool_call_id: "c1", content: '{"ok":true}' },
      ],
      temperature: 0.2,
      tools: [{ type: "function", function: { name: "f" } }],
      stream: true,
      stream_options: { include_usage: true },
    });
    const plain = chatBody({ ...EMPTY_SETTINGS, model: "gpt", stream: false }, [{ role: "user", content: "x" }]);
    expect(plain).toEqual({ model: "gpt", messages: [{ role: "user", content: "x" }] });
  });

  it("says what went wrong, from the gateway's error", () => {
    expect(errorText(401, '{"error":{"message":"invalid key"}}')).toBe("401: invalid key");
    expect(errorText(404, '{"title":"Not Found","detail":"no such model"}')).toBe("404: no such model");
    expect(errorText(502, "upstream down")).toBe("502: upstream down");
    expect(errorText(500, "")).toBe("The gateway answered 500.");
  });

  it("reads the other endpoints' answers", () => {
    expect(responsesText({ output: [{ type: "message", content: [{ type: "output_text", text: "Hi" }, { type: "refusal" }] }] })).toBe("Hi");
    expect(responsesText({ output_text: "Short" })).toBe("Short");
    expect(embeddingSummary({ data: [{ embedding: [1, 2, 3, 4, 5, 6, 7] }] })).toEqual({ count: 1, dimensions: 7, head: [1, 2, 3, 4, 5, 6] });
    expect(imageSources({ data: [{ url: "https://x/y.png" }, { b64_json: "AAA" }, {}] })).toEqual(["https://x/y.png", "data:image/png;base64,AAA"]);
    expect(prettyArguments('{"a":1}')).toBe('{\n  "a": 1\n}');
    expect(prettyArguments("{unfinished")).toBe("{unfinished");
  });
});
