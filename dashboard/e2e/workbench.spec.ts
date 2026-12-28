import { expect, test, type Page } from "@playwright/test";
import { admin, chat, MASTER, person, signIn } from "./support";

const OPENAI = process.env.E2E_MOCK_URL ?? "http://127.0.0.1:19998/v1";

let n = 0;
const unique = (what: string) => `${what}-${Date.now().toString(36)}-${n++}`;

async function choose(page: Page, label: string, option: string) {
  await page.getByLabel(label, { exact: true }).click();
  await page.getByRole("option", { name: option, exact: true }).click();
}

test.describe("tags, access groups, the model hub, the debugger and the playground", () => {
  let email: string;
  test.beforeAll(async ({ request }) => {
    email = await person(request);
  });
  test.beforeEach(async ({ page }) => signIn(page, email));

  test("a tag is registered, shows its spend, is described and taken off the register", async ({ page, request }) => {
    const tag = unique("tag");
    // Spend under the tag before it is registered still counts.
    const resp = await request.post(`${process.env.E2E_GATEWAY_URL ?? "http://127.0.0.1:14001"}/v1/chat/completions`, {
      headers: { authorization: `Bearer ${MASTER}` },
      data: { model: "gpt-4o", messages: [{ role: "user", content: "tagged" }], tags: [tag] },
    });
    expect(resp.status()).toBe(200);

    await page.goto("/tags");
    await page.getByRole("button", { name: "Register a tag" }).click();
    const dialog = page.getByRole("dialog", { name: "Register a tag" });
    await dialog.getByRole("button", { name: "Register" }).click();
    await expect(dialog.getByText("Name the tag.")).toBeVisible();
    await dialog.getByLabel("Name").fill(tag);
    await dialog.getByLabel("Description").fill("Search experiments");
    await dialog.getByRole("button", { name: "Register" }).click();
    await expect(page.getByRole("heading", { name: tag })).toBeVisible();
    await expect(page.getByText("Shared")).toBeVisible();
    await expect
      .poll(
        async () => {
          await page.reload();
          return page.getByTestId("tag-requests").textContent();
        },
        { timeout: 15000 },
      )
      .toBe("1 requests");

    // Metadata must be a JSON object.
    await page.getByLabel("Metadata").fill("[1, 2]");
    await page.getByRole("button", { name: "Save" }).click();
    await expect(page.getByText("Metadata is a JSON object", { exact: false })).toBeVisible();
    await page.getByLabel("Metadata").fill('{"owner": "search team"}');
    await page.getByRole("button", { name: "Save" }).click();
    await expect(page.getByText("Tag saved")).toBeVisible();
    const stored = await admin(request, "GET", `/admin/v1/tags/${page.url().split("/").pop()}`);
    expect(stored.metadata).toEqual({ owner: "search team" });
    expect(stored.description).toBe("Search experiments");

    // Its budgets and limits are on its page, and its requests a link away.
    await expect(page.getByRole("link", { name: "Its requests" })).toHaveAttribute("href", `/logs?tag=${tag}`);
    await expect(page.getByRole("link", { name: "Its usage" })).toHaveAttribute("href", `/usage?tag=${tag}`);

    await page.getByRole("button", { name: "Take off the register" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Take it off" }).click();
    await expect(page).toHaveURL(/\/tags$/);
    await expect(page.getByTestId(`tag-${tag}`)).toHaveCount(0);
  });

  test("an access group is added, allowed by its reference, changed, and deleted once nothing uses it", async ({ page, request }) => {
    const name = unique("group");
    await page.goto("/access-groups");
    await expect(page.getByTestId("file-group-everyday").or(page.getByText("None.").first())).toBeVisible();
    await page.getByRole("button", { name: "Add a group" }).click();
    let dialog = page.getByRole("dialog", { name: "Add an access group" });
    await dialog.getByLabel("Name").fill(name);
    await dialog.getByLabel("Models", { exact: true }).fill("group:other");
    await dialog.getByLabel("Models", { exact: true }).press("Enter");
    await dialog.getByRole("button", { name: "Add group" }).click();
    await expect(dialog.getByText("A group cannot contain another group.")).toBeVisible();
    await dialog.getByRole("button", { name: "Remove group:other" }).click();
    await dialog.getByLabel("Models", { exact: true }).fill("gpt-4o");
    await dialog.getByLabel("Models", { exact: true }).press("Enter");
    await dialog.getByRole("button", { name: "Add group" }).click();
    await expect(dialog).toBeHidden();
    const row = page.getByTestId(`group-${name}`);
    await expect(row).toContainText("gpt-4o");
    const reference = (await page.getByTestId(`reference-${name}`).textContent())!.trim();
    expect(reference).toMatch(/^group:[0-9a-f-]{36}$/);

    // A key allowed the group may call its models and no others.
    const key = (await admin(request, "POST", "/admin/v1/keys", { name: unique("k"), models: [reference] })).key as string;
    expect((await chat(request, key, "gpt-4o")).status()).toBe(200);
    expect((await chat(request, key, "claude-sonnet")).status()).toBe(403);

    // Changed, it applies to the key at once.
    await row.getByRole("button", { name: `Edit ${name}` }).click();
    dialog = page.getByRole("dialog", { name: `Edit ${name}` });
    await dialog.getByLabel("Models", { exact: true }).fill("claude-sonnet");
    await dialog.getByLabel("Models", { exact: true }).press("Enter");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog).toBeHidden();
    await expect(row).toContainText("claude-sonnet");
    await expect.poll(async () => (await chat(request, key, "claude-sonnet")).status()).toBe(200);

    // Still allowed somewhere, it stays.
    await row.getByRole("button", { name: `Delete ${name}` }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete" }).click();
    await expect(page.getByText(`${name} is still allowed or granted somewhere`)).toBeVisible();
    await expect(row).toBeVisible();
    const keyId = (await admin(request, "GET", "/admin/v1/keys?limit=200")).data.find((k: { key_alias?: string; models: string[] }) => k.models.includes(reference)).id;
    await admin(request, "DELETE", `/admin/v1/keys/${keyId}`);
    await page.keyboard.press("Escape");
    await row.getByRole("button", { name: `Delete ${name}` }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete" }).click();
    await expect(row).toHaveCount(0);
  });

  test("the model hub lists models with prices, and the public page shows what it may", async ({ page, request, browser }) => {
    const group = unique("hub");
    const model = `${group}-model`;
    await admin(request, "POST", "/admin/v1/stored_models", { model_group: group, provider: "openai", model, api_base: OPENAI, api_key: "mock-key" });
    await admin(request, "PUT", "/admin/v1/pricing/overrides", { provider: "openai", model, prices: { input_cost_per_token: "0.0000025", output_cost_per_token: "0.00001" } });

    await page.goto("/model-hub");
    await expect(page.getByText("Anyone can see this catalogue at /hub")).toBeVisible();
    const row = page.getByTestId(`hub-${group}`);
    await expect
      .poll(
        async () => {
          await page.reload();
          await page.getByRole("table", { name: "Models" }).waitFor();
          return row.count();
        },
        { timeout: 15000 },
      )
      .toBe(1);
    await expect(row).toContainText("$2.5");
    await expect(row).toContainText("$10");
    await expect(row).toContainText("1 deployment");
    await expect(page.getByTestId("hub-broken")).toBeVisible();

    await page.getByLabel("Search").fill(group);
    await expect(page.getByTestId("hub-gpt-4o")).toHaveCount(0);
    await expect(row).toBeVisible();
    await page.getByLabel("Search").fill("");
    await choose(page, "Order", "Cheapest first");
    await expect(page.getByRole("row").nth(1)).toHaveAttribute("data-testid", `hub-${group}`);

    // Signed out, the public page leaves out what the configuration hides, and how it is arranged.
    const context = await browser.newContext();
    const outside = await context.newPage();
    await outside.goto("/hub");
    await expect(outside.getByRole("heading", { name: "Models" })).toBeVisible();
    await expect(outside.getByTestId(`hub-${group}`)).toContainText("$2.5");
    await expect(outside.getByTestId(`hub-${group}`)).not.toContainText("deployment");
    await expect(outside.getByTestId("hub-gpt-4o")).toBeVisible();
    await expect(outside.getByTestId("hub-broken")).toHaveCount(0);
    await context.close();
    await admin(request, "DELETE", `/admin/v1/pricing/overrides?provider=openai&model=${model}`);
  });

  test("the debugger shows the provider request, with credentials hidden", async ({ page }) => {
    await page.goto("/debugger");
    await page.getByRole("button", { name: "Show the requests" }).click();
    await expect(page.getByText("Not JSON")).toBeVisible();
    await choose(page, "Model", "gpt-4o");
    await expect(page.getByLabel("Request body")).toHaveValue(/"model": "gpt-4o"/);
    await page.getByRole("button", { name: "Show the requests" }).click();
    const card = page.getByTestId("preview-gpt-4o-a");
    await expect(card).toContainText("openai · mock-gpt");
    await expect(card.getByLabel("Address")).toContainText("/v1/chat/completions");
    const auth = card.getByRole("row").filter({ hasText: "authorization" });
    await expect(auth).toContainText("(hidden)");
    await expect(card).not.toContainText("mock-key");
    await expect(card.getByLabel("Body")).toContainText('"model": "mock-gpt"');
    await expect(card.getByLabel("Body")).toContainText("What is the capital of Norway?");

    await page.getByLabel("Request body").fill('{"model": "nothing-here", "messages": [{"role": "user", "content": "x"}]}');
    await page.getByRole("button", { name: "Show the requests" }).click();
    await expect(page.getByText("no model is named `nothing-here`")).toBeVisible();
  });

  test("the playground streams answers, compares models and answers tool calls", async ({ page, request }) => {
    const tools = unique("tools");
    await admin(request, "POST", "/admin/v1/stored_models", { model_group: tools, provider: "openai", model: "mock-tool", api_base: OPENAI, api_key: "mock-key" });

    await page.goto("/playground");
    await page.getByLabel("Message").fill("Hello there");
    await page.getByRole("button", { name: "Send" }).click();
    await expect(page.getByText("Give a key to call models with.")).toBeVisible();

    // A key for the hour, made here.
    await page.getByRole("button", { name: "Make a key for an hour" }).click();
    await expect(page.getByText("A key for the next hour is in use")).toBeVisible();
    await expect(page.getByText(/Made here; it stops working at/)).toBeVisible();

    await choose(page, "Model", "gpt-4o");
    await page.getByRole("button", { name: "Compare with another model" }).click();
    const second = page.getByTestId("column-2");
    await second.getByLabel("Model").click();
    await page.getByRole("option", { name: "claude-sonnet", exact: true }).click();
    await page.getByLabel("System prompt").fill("Be brief.");
    await page.getByRole("button", { name: "Send" }).click();
    const first = page.getByTestId("column-1");
    await expect(first.getByTestId("answer")).toContainText("Echo: Hello there");
    await expect(second.getByTestId("answer")).toContainText("Echo: Hello there");
    await expect(first.getByTestId("stats")).toContainText(/\d+ ms/);
    await expect(first.getByTestId("stats")).toContainText(/\d+ in, \d+ out/);

    // The conversation goes on, in each column.
    await page.getByLabel("Message").fill("And again");
    await page.getByLabel("Message").press("Control+Enter");
    await expect(first.getByTestId("answer").nth(1)).toContainText("Echo: And again");
    await expect(second.getByTestId("answer").nth(1)).toContainText("Echo: And again");

    // A model asking for a tool is answered as the tool would.
    await page.getByRole("button", { name: "Remove column 2" }).click();
    await page.getByRole("button", { name: "Start again" }).click();
    await choose(page, "Model", tools);
    await page.getByLabel("Tools").fill("not json");
    await page.getByLabel("Message").fill("Weather?");
    await page.getByRole("button", { name: "Send" }).click();
    await expect(page.getByText("Tools must be JSON")).toBeVisible();
    await page.getByLabel("Tools").fill('[{"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object"}}}]');
    await page.getByLabel("Message").fill("Weather?");
    await page.getByRole("button", { name: "Send" }).click();
    const column = page.getByTestId("column-1");
    await expect(column.getByTestId("tool-call")).toContainText("get_weather");
    await expect(column.getByTestId("tool-call")).toContainText('"location": "Paris"');
    await column.getByLabel("What get_weather returns").fill('{"temperature": 12}');
    await column.getByRole("button", { name: "Send the answer" }).click();
    await expect(column.getByText("Tool's answer")).toBeVisible();
    await expect(column.getByTestId("answer")).toHaveCount(2);

    // Other endpoints: embeddings.
    await choose(page, "Call", "Embeddings /v1/embeddings");
    await expect(page.getByLabel("Text to embed")).toBeVisible();
  });
});
