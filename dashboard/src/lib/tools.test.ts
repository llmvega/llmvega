import { describe, expect, it } from "vitest";
import {
  bytes,
  jsonObject,
  promptProblems,
  searchToolBody,
  searchToolProblems,
  serverBody,
  serverProblems,
  SHARED,
  variablesOf,
  versionBody,
  type PromptForm,
  type SearchToolForm,
  type ServerForm,
} from "./tools";

const server: ServerForm = {
  name: "docs",
  description: "",
  url: "https://mcp.example.com/mcp",
  owner: SHARED,
  headers: [],
  changeHeaders: false,
  allowedTools: [],
  availableToAll: false,
  enabled: true,
  timeoutMs: "30000",
  costPerCall: "",
  toolCosts: [],
};

describe("MCP servers", () => {
  it("accepts a plain server and keeps stored headers unless they change", () => {
    expect(serverProblems(server)).toEqual({});
    expect(serverBody(server)).not.toHaveProperty("headers");
    expect(serverBody(server)).not.toHaveProperty("organization_id");
    expect(serverBody({ ...server, changeHeaders: true })).toHaveProperty("headers", {});
    expect(serverBody({ ...server, owner: "org-1" }).organization_id).toBe("org-1");
  });

  it("names what is wrong", () => {
    expect(serverProblems({ ...server, name: "a__b" }).name).toBeDefined();
    expect(serverProblems({ ...server, url: "ftp://h/mcp" }).url).toBeDefined();
    expect(serverProblems({ ...server, timeoutMs: "0" }).timeoutMs).toBeDefined();
    expect(serverProblems({ ...server, owner: "" }).owner).toBeDefined();
    expect(serverProblems({ ...server, allowedTools: ["a", "a"] }).allowedTools).toBe("Each tool once.");
  });

  it("prices tool calls", () => {
    expect(serverBody(server)).toMatchObject({ cost_per_call: null, tool_costs: {} });
    const priced = { ...server, costPerCall: " 0.002 ", toolCosts: [{ tool: " add ", cost: "0.01" }] };
    expect(serverProblems(priced)).toEqual({});
    expect(serverBody(priced)).toMatchObject({ cost_per_call: "0.002", tool_costs: { add: "0.01" } });
    expect(serverProblems({ ...server, costPerCall: "-1" }).costPerCall).toBeDefined();
    expect(serverProblems({ ...server, toolCosts: [{ tool: "add", cost: "" }] }).toolCosts).toContain("price");
    expect(serverProblems({ ...server, toolCosts: [{ tool: "add", cost: "1" }, { tool: "add", cost: "2" }] }).toolCosts).toBe("Each tool once.");
  });

  it("checks headers only when they change", () => {
    const h = (name: string, value = "v") => ({ ...server, changeHeaders: true, headers: [{ name, value }] });
    expect(serverProblems(h("Authorization")).headers).toBeUndefined();
    expect(serverProblems(h("Host")).headers).toContain("set by the gateway");
    expect(serverProblems(h("X-A", "")).headers).toBeDefined();
    expect(serverProblems(h("bad name")).headers).toBeDefined();
    expect(serverProblems({ ...h("X-A"), headers: [{ name: "X-A", value: "1" }, { name: "x-a", value: "2" }] }).headers).toBe("Each header once.");
    expect(serverProblems({ ...h("Host"), changeHeaders: false }).headers).toBeUndefined();
  });
});

const tool: SearchToolForm = {
  name: "web",
  description: "",
  provider: "tavily",
  apiKey: "tvly-1",
  hasKey: false,
  removeKey: false,
  apiBase: "",
  engineId: "",
  costPerQuery: "",
  owner: SHARED,
  availableToAll: false,
  enabled: true,
  timeoutMs: "30000",
};

describe("search tools", () => {
  it("needs what each provider needs", () => {
    expect(searchToolProblems(tool)).toEqual({});
    expect(searchToolProblems({ ...tool, apiKey: "" }).apiKey).toContain("Tavily");
    expect(searchToolProblems({ ...tool, apiKey: "", hasKey: true })).toEqual({});
    expect(searchToolProblems({ ...tool, apiKey: "", hasKey: true, removeKey: true }).apiKey).toBeDefined();
    expect(searchToolProblems({ ...tool, provider: "searxng", apiKey: "" }).apiBase).toContain("SearXNG");
    expect(searchToolProblems({ ...tool, provider: "searxng", apiKey: "", apiBase: "http://searx.local" })).toEqual({});
    expect(searchToolProblems({ ...tool, provider: "google_pse" }).engineId).toBeDefined();
    expect(searchToolProblems({ ...tool, costPerQuery: "-1" }).costPerQuery).toBeDefined();
    expect(searchToolProblems({ ...tool, costPerQuery: "0.005" })).toEqual({});
  });

  it("sends a key only when one is typed or removed", () => {
    expect(searchToolBody(tool).api_key).toBe("tvly-1");
    expect(searchToolBody({ ...tool, apiKey: "", hasKey: true })).not.toHaveProperty("api_key");
    expect(searchToolBody({ ...tool, apiKey: "", hasKey: true, removeKey: true }).api_key).toBe("");
    expect(searchToolBody({ ...tool, engineId: "cx" }).engine_id).toBeUndefined();
  });
});

describe("prompts", () => {
  it("finds the variables each once, in order", () => {
    expect(variablesOf([{ role: "system", content: "Hi {{ name }} about {{topic}}; {{name}} again" }])).toEqual({ variables: ["name", "topic"] });
    expect(variablesOf([{ role: "user", content: "JSON {\"a\": 1} stays" }])).toEqual({ variables: [] });
    expect(variablesOf([{ role: "user", content: "{{ open" }]).error).toContain("never closed");
    expect(variablesOf([{ role: "user", content: "{{1x}}" }]).error).toContain("not a variable");
  });

  const form: PromptForm = { name: "support", description: "", owner: SHARED, messages: [{ role: "system", content: "Be kind to {{customer}}." }], model: "", parameters: "", note: "", live: true };

  it("checks a prompt before it is sent", () => {
    expect(promptProblems(form, true)).toEqual({});
    expect(promptProblems({ ...form, name: "has space" }, true).name).toBeDefined();
    expect(promptProblems({ ...form, name: "has space" }, false).name).toBeUndefined();
    expect(promptProblems({ ...form, messages: [] }, true).messages).toBeDefined();
    expect(promptProblems({ ...form, parameters: "[1]" }, true).parameters).toBeDefined();
    expect(versionBody({ ...form, parameters: '{"temperature": 0.2}', model: " gpt " })).toMatchObject({ model: "gpt", parameters: { temperature: 0.2 }, live: true });
  });
});

describe("shared", () => {
  it("reads JSON objects and sizes", () => {
    expect(jsonObject("")).toEqual({ value: {} });
    expect(jsonObject("{")).toHaveProperty("error");
    expect(jsonObject("null")).toHaveProperty("error");
    expect(bytes(512)).toBe("512 B");
    expect(bytes(1536)).toBe("1.5 KB");
    expect(bytes(50 * 1024 * 1024)).toBe("50 MB");
  });
});
