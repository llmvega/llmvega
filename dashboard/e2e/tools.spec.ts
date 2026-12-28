import { expect, test, type APIRequestContext, type Page } from "@playwright/test";
import { admin, GATEWAY, MOCK, person, signIn } from "./support";

let n = 0;
const unique = (what: string) => `${what}-${Date.now().toString(36)}-${n++}`;

async function choose(page: Page, label: string, option: string) {
  await page.getByLabel(label, { exact: true }).click();
  await page.getByRole("option", { name: option, exact: true }).click();
}

/** A key made with the master key, with its secret. */
async function key(request: APIRequestContext, name: string) {
  const made = await admin(request, "POST", "/admin/v1/keys", { name });
  return { id: made.id as string, secret: made.key as string, name };
}

async function toolNames(request: APIRequestContext, secret: string): Promise<string[]> {
  const resp = await request.get(`${GATEWAY}/mcp-rest/tools/list`, { headers: { authorization: `Bearer ${secret}` } });
  expect(resp.ok()).toBeTruthy();
  return ((await resp.json()).tools as { name: string }[]).map((t) => t.name).sort();
}

test.describe("MCP servers, search tools, prompts and vector stores", () => {
  let email: string;
  test.beforeAll(async ({ request }) => {
    email = await person(request);
  });
  test.beforeEach(async ({ page }) => signIn(page, email));

  test("an MCP server is added, its tools listed and tried, granted to a key and deleted", async ({ page, request }) => {
    const name = unique("srv").replace(/-/g, "_");
    const caller = await key(request, unique("mcp-caller"));

    await page.goto("/mcp-servers");
    await page.getByRole("button", { name: "Add a server" }).click();
    const dialog = page.getByRole("dialog", { name: "Add an MCP server" });
    await dialog.getByLabel("Name").fill(name);
    await dialog.getByLabel("Address").fill("ftp://nowhere");
    await dialog.getByRole("button", { name: "Add server" }).click();
    await expect(dialog.getByText("An http:// or https:// address.")).toBeVisible();
    await dialog.getByLabel("Address").fill(`${MOCK}/mcp`);
    await dialog.getByRole("button", { name: "Add a header" }).click();
    await dialog.getByLabel("Header 1 name").fill("X-Tenant");
    await dialog.getByLabel("Header 1 value").fill("sealed-header-value");
    await dialog.getByLabel("A tool call costs (dollars)").fill("0.002");
    await dialog.getByRole("button", { name: "Price a tool" }).click();
    await dialog.getByLabel("Priced tool 1", { exact: true }).fill("echo");
    await dialog.getByLabel("Priced tool 1 cost").fill("x");
    await dialog.getByRole("button", { name: "Add server" }).click();
    await expect(dialog.getByText("Give each tool its name and a price in dollars.")).toBeVisible();
    await dialog.getByLabel("Priced tool 1 cost").fill("0.01");
    await dialog.getByRole("button", { name: "Add server" }).click();
    const row = page.getByTestId(`server-${name}`);
    await expect(row).toBeVisible();
    await expect(page.getByText("sealed-header-value")).toHaveCount(0);
    const saved = ((await admin(request, "GET", "/admin/v1/mcp_servers")).data as { name: string }[]).find((s) => s.name === name);
    expect(saved).toMatchObject({ cost_per_call: "0.002", tool_costs: { echo: "0.01" } });

    // Its tools, and one tried.
    await row.getByRole("button", { name: `Open ${name}` }).click();
    await expect(page.getByTestId("tool-echo")).toBeVisible();
    await expect(page.getByText("Header names sent: x-tenant.")).toBeVisible();
    const tryForm = page.getByRole("form", { name: "Try a tool" });
    await choose(page, "Tool", "echo");
    await tryForm.getByLabel("Arguments (JSON)").fill('{"text": "hello from the dashboard"}');
    await tryForm.getByRole("button", { name: "Call" }).click();
    await expect(page.getByTestId("tool-result")).toContainText("hello from the dashboard");

    // Granted to a key, which then sees its tools.
    expect(await toolNames(request, caller.secret)).not.toContain(`${name}__echo`);
    await page.getByRole("button", { name: "Grant", exact: true }).click();
    const grant = page.getByRole("form", { name: "Grant" });
    await grant.getByLabel("Key", { exact: true }).click();
    await page.getByRole("option", { name: caller.name, exact: true }).click();
    await grant.getByRole("button", { name: "Grant" }).click();
    await expect(page.getByTestId(`grant-key-${caller.id}`)).toContainText("Every tool");
    await expect.poll(() => toolNames(request, caller.secret)).toContain(`${name}__echo`);

    // Deleted, with its grants.
    await row.getByRole("button", { name: `Delete ${name}` }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete" }).click();
    await expect(row).toHaveCount(0);
    await expect.poll(() => toolNames(request, caller.secret)).not.toContain(`${name}__echo`);
  });

  test("an access group grants its MCP servers together", async ({ page, request }) => {
    const server = unique("grp_srv").replace(/-/g, "_");
    await admin(request, "POST", "/admin/v1/mcp_servers", { name: server, url: `${MOCK}/mcp`, allowed_tools: ["add"] });
    const caller = await key(request, unique("group-caller"));
    const group = unique("tools");

    await page.goto("/access-groups");
    await page.getByRole("button", { name: "Add a group" }).click();
    const dialog = page.getByRole("dialog", { name: "Add an access group" });
    await dialog.getByLabel("Name").fill(group);
    await dialog.getByLabel("MCP servers").fill(server);
    await dialog.getByLabel("MCP servers").press("Enter");
    await dialog.getByRole("button", { name: "Add group" }).click();
    const row = page.getByTestId(`group-${group}`);
    await expect(row).toContainText(server);

    await row.getByRole("button", { name: "Who may use them" }).click();
    await page.getByRole("button", { name: "Grant", exact: true }).click();
    const grant = page.getByRole("form", { name: "Grant" });
    await grant.getByLabel("Key", { exact: true }).click();
    await page.getByRole("option", { name: caller.name, exact: true }).click();
    await grant.getByRole("button", { name: "Grant" }).click();
    await expect(page.getByTestId(`grant-key-${caller.id}`)).toBeVisible();
    await expect.poll(() => toolNames(request, caller.secret)).toEqual([`${server}__add`]);

    // A granted group is not deleted by surprise.
    await row.getByRole("button", { name: `Delete ${group}` }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete" }).click();
    await expect(page.getByText("still allowed or granted somewhere")).toBeVisible();
  });

  test("a search tool is added with a sealed key, tried and deleted", async ({ page }) => {
    const name = unique("web");
    await page.goto("/search-tools");
    await page.getByRole("button", { name: "Add a search tool" }).click();
    const dialog = page.getByRole("dialog", { name: "Add a search tool" });
    await dialog.getByLabel("Name").fill(name);
    await dialog.getByRole("button", { name: "Add search tool" }).click();
    await expect(dialog.getByText("Tavily needs its key.")).toBeVisible();
    await dialog.getByLabel("Key").fill("mock-key");
    await dialog.getByLabel("Address").fill(`${MOCK}/search/tavily`);
    await dialog.getByLabel("A search costs (dollars)").fill("0.005");
    await dialog.getByRole("button", { name: "Add search tool" }).click();
    const row = page.getByTestId(`search-tool-${name}`);
    await expect(row).toContainText("Tavily");
    await expect(row).toContainText("$0.005");

    await row.getByRole("button", { name: `Open ${name}` }).click();
    const form = page.getByRole("form", { name: "Try a search" });
    await form.getByLabel("Query").fill("gateways");
    await form.getByRole("button", { name: "Search" }).click();
    await expect(page.getByTestId("search-result").first()).toContainText("Result 1 for gateways");

    await row.getByRole("button", { name: `Delete ${name}` }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete" }).click();
    await expect(row).toHaveCount(0);
  });

  test("a prompt is written, given a new version, rolled back and filled in", async ({ page, request }) => {
    const name = unique("support");
    await page.goto("/prompts");
    await page.getByRole("button", { name: "Add a prompt" }).click();
    const dialog = page.getByRole("dialog", { name: "Add a prompt" });
    await dialog.getByLabel("Name", { exact: true }).fill(name);
    await dialog.getByLabel("Message 1", { exact: true }).fill("Help {{customer}} kindly.");
    await expect(dialog.getByTestId("prompt-variables")).toHaveText("Variables: customer");
    await dialog.getByRole("button", { name: "Add prompt" }).click();
    const row = page.getByTestId(`prompt-${name}`);
    await expect(row).toBeVisible();

    await row.getByRole("button", { name: `Open ${name}` }).click();
    await page.getByRole("button", { name: "New version" }).click();
    const version = page.getByRole("form", { name: "New version" });
    await version.getByLabel("Message 1", { exact: true }).fill("Help {{customer}} briefly, about {{topic}}.");
    await version.getByLabel("What changed").fill("Shorter");
    await version.getByRole("button", { name: "Add version" }).click();
    await expect(page.getByTestId("version-2")).toContainText("Live");
    await expect(page.getByTestId("version-2")).toContainText("customer, topic");

    // Back to the first version: requests get it again.
    await page.getByTestId("version-1").getByRole("button", { name: "Make live" }).click();
    await expect(page.getByTestId("version-1")).toContainText("Live");
    const stored = (await admin(request, "GET", "/admin/v1/prompts")).data.find((p: { name: string }) => p.name === name);
    expect(stored.live_version).toBe(1);

    const fill = page.getByRole("form", { name: "Fill in a version" });
    await fill.getByLabel("customer").fill("Ada");
    await fill.getByRole("button", { name: "Fill in" }).click();
    await expect(page.getByTestId("rendered-message")).toContainText("Help Ada kindly.");
  });

  test("a caller's vector store is seen, searched, renamed and deleted by an administrator", async ({ page, request }) => {
    const caller = await key(request, unique("rag"));
    const auth = { authorization: `Bearer ${caller.secret}` };
    const uploaded = await request.post(`${GATEWAY}/v1/files`, {
      headers: auth,
      multipart: { purpose: "assistants", file: { name: "fruit.txt", mimeType: "text/plain", buffer: Buffer.from("apples and pears grow in the orchard") } },
    });
    expect(uploaded.ok(), await uploaded.text()).toBeTruthy();
    const fileId = (await uploaded.json()).id;
    const made = await request.post(`${GATEWAY}/v1/vector_stores`, { headers: auth, data: { name: unique("orchard"), file_ids: [fileId] } });
    expect(made.ok(), await made.text()).toBeTruthy();
    const store = await made.json();
    await expect
      .poll(async () => (await (await request.get(`${GATEWAY}/v1/vector_stores/${store.id}/files/${fileId}`, { headers: auth })).json()).status, { timeout: 15000 })
      .toBe("completed");

    await page.goto("/vector-stores");
    const row = page.getByTestId(`store-${store.id}`);
    await expect(row).toContainText(store.name);
    await row.getByRole("button", { name: `Open ${store.name}` }).click();
    await expect(page.getByTestId("file-fruit.txt")).toContainText("completed");

    const search = page.getByRole("form", { name: "Search the store" });
    await search.getByLabel("Query").fill("apples");
    await search.getByRole("button", { name: "Search" }).click();
    await expect(page.getByTestId("store-hit").first()).toContainText("apples and pears");

    const renamed = unique("renamed");
    await page.getByRole("button", { name: "Rename" }).click();
    await page.getByRole("form", { name: "Rename" }).getByLabel("Name").fill(renamed);
    await page.getByRole("form", { name: "Rename" }).getByRole("button", { name: "Save" }).click();
    await expect(row).toContainText(renamed);

    await row.getByRole("button", { name: `Delete ${renamed}` }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete" }).click();
    await expect(row).toHaveCount(0);
    const gone = await request.get(`${GATEWAY}/v1/vector_stores/${store.id}`, { headers: auth });
    expect(gone.status()).toBe(404);
  });
});
