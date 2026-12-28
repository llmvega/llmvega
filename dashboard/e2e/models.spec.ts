import { expect, test, type Page } from "@playwright/test";
import { admin, chat, MASTER, person, signIn } from "./support";

const MOCK = process.env.E2E_MOCK_URL ?? "http://127.0.0.1:19998/v1";

let n = 0;
const unique = (what: string) => `${what}-${Date.now().toString(36)}-${n++}`;

async function choose(page: Page, label: string, option: string) {
  await page.getByLabel(label, { exact: true }).click();
  await page.getByRole("option", { name: option, exact: true }).click();
}

test.describe("models and credentials", () => {
  let email: string;
  test.beforeAll(async ({ request }) => {
    email = await person(request);
  });
  test.beforeEach(async ({ page }) => signIn(page, email));

  test("a model added here is listed beside the file's and takes requests at once", async ({ page, request }) => {
    const group = unique("added");
    await page.goto("/models");
    // The file's models are there, marked as such, and cannot be changed here.
    const fileRow = page.getByTestId("model-gpt-4o-mock-gpt");
    await expect(fileRow).toContainText("Config file");
    await expect(fileRow.getByRole("button")).toHaveCount(0);

    await page.getByRole("button", { name: "Add a model" }).first().click();
    const dialog = page.getByRole("dialog", { name: "Add a model" });
    await dialog.getByLabel("Model group").fill(group);
    await choose(page, "Provider", "openai");
    await dialog.getByLabel("The provider's model").fill("mock-added");
    await dialog.getByLabel("Address").fill(MOCK);

    // A wrong key fails the test, before anything is saved.
    await dialog.getByLabel("API key").fill("wrong-key");
    await dialog.getByRole("button", { name: "Test the connection" }).click();
    await expect(dialog.getByRole("alert").filter({ hasText: /API key|401|auth/i })).toBeVisible();
    await dialog.getByLabel("API key").fill("mock-key");
    await dialog.getByRole("button", { name: "Test the connection" }).click();
    await expect(dialog.getByText(/The model answered in \d+ ms/)).toBeVisible();
    await dialog.getByRole("button", { name: "Add the model" }).click();
    await expect(dialog).toBeHidden();

    const row = page.getByTestId(`model-${group}-mock-added`);
    await expect(row).toContainText("Added here");
    expect((await chat(request, MASTER, group)).status()).toBe(200);

    // Blocked, it takes nothing; removed, it is gone.
    await row.getByRole("button", { name: `Actions for ${group} mock-added` }).click();
    await page.getByRole("menuitem", { name: "Block" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Block", exact: true }).click();
    await expect(row).toContainText("Blocked");
    expect((await chat(request, MASTER, group)).status()).not.toBe(200);
    await row.getByRole("button", { name: `Actions for ${group} mock-added` }).click();
    await page.getByRole("menuitem", { name: "Remove" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Remove", exact: true }).click();
    await expect(row).toHaveCount(0);
  });

  test("models can share a saved credential, and follow it when it changes", async ({ page, request }) => {
    const name = unique("cred");
    const group = unique("shared");
    await page.goto("/credentials");
    await page.getByRole("button", { name: "Add a credential" }).first().click();
    let dialog = page.getByRole("dialog", { name: "Add a credential" });
    await dialog.getByLabel("Name").fill(name);
    await dialog.getByLabel("API key").fill("not-the-key");
    await dialog.getByRole("button", { name: "Add the credential" }).click();
    await expect(dialog).toBeHidden();
    const row = page.getByRole("row").filter({ hasText: name });
    await expect(row).toContainText("API key");
    await expect(page.getByText("not-the-key")).toHaveCount(0);

    // A model using it, made through the API to keep this test about credentials.
    await admin(request, "POST", "/admin/v1/stored_models", { model_group: group, provider: "openai", model: "m", api_base: MOCK, credential: name });
    expect((await chat(request, MASTER, group)).status()).not.toBe(200);
    await page.reload();
    await expect(row.getByRole("cell").nth(3)).toHaveText("1");
    await expect(row.getByRole("button", { name: `Delete ${name}` })).toBeDisabled();

    // Its values replaced here, the model works without being touched.
    await row.getByRole("button", { name: `Edit ${name}` }).click();
    dialog = page.getByRole("dialog", { name: `Edit ${name}` });
    await dialog.getByLabel("Replace its values").check();
    await dialog.getByLabel("API key").fill("mock-key");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog).toBeHidden();
    expect((await chat(request, MASTER, group)).status()).toBe(200);
  });

  test("a model's settings are edited without retyping its secrets", async ({ page, request }) => {
    const group = unique("edit");
    await admin(request, "POST", "/admin/v1/stored_models", { model_group: group, provider: "openai", model: "mock-one", api_base: MOCK, api_key: "mock-key" });
    await page.goto("/models");
    const row = page.getByTestId(`model-${group}-mock-one`);
    await row.getByRole("button", { name: `Actions for ${group} mock-one` }).click();
    await page.getByRole("menuitem", { name: "Edit" }).click();
    const dialog = page.getByRole("dialog", { name: `Edit ${group} · mock-one` });
    await expect(dialog.getByText("Has its own: an API key.")).toBeVisible();
    await dialog.getByLabel("The provider's model").fill("mock-two");
    await dialog.getByLabel("Requests a minute").fill("600");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog).toBeHidden();
    const edited = page.getByTestId(`model-${group}-mock-two`);
    await expect(edited).toContainText("600 rpm");
    expect((await chat(request, MASTER, group)).status()).toBe(200);
  });

  test("a model added here is priced as a catalog model, then by its own prices", async ({ page, request }) => {
    const group = unique("priced");
    const made = await admin(request, "POST", "/admin/v1/stored_models", { model_group: group, provider: "openai", model: "mock-own", api_base: MOCK, api_key: "mock-key" });
    const cost = async () => (await chat(request, MASTER, group)).headers()["x-llmvega-response-cost"];
    expect(await cost()).toBeUndefined();

    await page.goto("/models");
    const row = page.getByTestId(`model-${group}-mock-own`);
    const edit = async () => {
      await row.getByRole("button", { name: `Actions for ${group} mock-own` }).click();
      await page.getByRole("menuitem", { name: "Edit" }).click();
      return page.getByRole("dialog", { name: `Edit ${group} · mock-own` });
    };
    let dialog = await edit();
    await dialog.getByLabel("Priced as").fill("gpt-4o-mini");
    await dialog.getByLabel("Input, per token (USD)").fill("free");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog.getByText("A decimal number, such as 0.0000025.")).toBeVisible();
    await dialog.getByLabel("Input, per token (USD)").fill("");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog).toBeHidden();
    expect(Number(await cost())).toBeGreaterThan(0);

    dialog = await edit();
    await expect(dialog.getByLabel("Priced as")).toHaveValue("gpt-4o-mini");
    await dialog.getByLabel("Input, per token (USD)").fill("1");
    await dialog.getByLabel("Output, per token (USD)").fill("0");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog).toBeHidden();
    const saved = await admin(request, "GET", `/admin/v1/stored_models/${made.id}`);
    expect(saved).toMatchObject({ base_model: "gpt-4o-mini", prices: { input_cost_per_token: "1", output_cost_per_token: "0" } });
    const answer = await chat(request, MASTER, group);
    expect(Number(answer.headers()["x-llmvega-response-cost"])).toBe((await answer.json()).usage.prompt_tokens);
  });

  test("a group named with a * answers every name it matches", async ({ page, request }) => {
    const group = unique("plain");
    await admin(request, "POST", "/admin/v1/stored_models", { model_group: group, provider: "openai", model: "mock-own", api_base: MOCK, api_key: "mock-key" });
    await page.goto("/models");
    await page.getByTestId(`model-${group}-mock-own`).getByRole("button", { name: `Actions for ${group} mock-own` }).click();
    await page.getByRole("menuitem", { name: "Edit" }).click();
    const dialog = page.getByRole("dialog", { name: `Edit ${group} · mock-own` });
    await dialog.getByLabel("The provider's model").fill("*");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog.getByText("Only * on its own, and only in a group whose name has a *.")).toBeVisible();
    await dialog.getByLabel("Model group").fill(`${group}/*/*`);
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog.getByText("One * at most.")).toBeVisible();
    await dialog.getByLabel("Model group").fill(`${group}/*`);
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog).toBeHidden();
    const answer = await chat(request, MASTER, `${group}/mock-any`);
    expect(answer.status()).toBe(200);
  });

  test("a group added here is given a description and a cache policy", async ({ page, request }) => {
    const group = unique("settled");
    await admin(request, "POST", "/admin/v1/stored_models", { model_group: group, provider: "openai", model: "mock-own", api_base: MOCK, api_key: "mock-key" });
    await page.goto("/models");
    const row = page.getByTestId(`group-settings-${group}`);
    await expect(row).toContainText("The gateway's");
    await row.getByRole("button", { name: `Settings of ${group}` }).click();
    const dialog = page.getByRole("dialog", { name: `Settings of ${group}` });
    await dialog.getByLabel("Description").fill("For the end-to-end tests");
    await dialog.getByLabel("Kept for, in seconds").fill("0");
    await dialog.getByRole("button", { name: "Save the settings" }).click();
    await expect(dialog.getByText("A whole number of seconds, at least 1.")).toBeVisible();
    await dialog.getByLabel("Kept for, in seconds").fill("60");
    await dialog.getByRole("combobox", { name: "Cache", exact: true }).click();
    await page.getByRole("option", { name: "Not cached" }).click();
    await dialog.getByRole("button", { name: "Save the settings" }).click();
    await expect(dialog).toBeHidden();
    await expect(row).toContainText("For the end-to-end tests");
    await expect(row).toContainText("Not cached, 60 s");
    const saved = await admin(request, "GET", "/admin/v1/model_group_settings");
    expect(saved.data.find((s: { name: string }) => s.name === group)).toMatchObject({ description: "For the end-to-end tests", cache_enabled: false, cache_ttl_secs: 60 });

    await page.goto("/model-hub");
    await expect(page.getByTestId(`hub-${group}`)).toContainText("For the end-to-end tests");
  });

  test("prices can be set between releases, and removed again", async ({ page }) => {
    const model = unique("priced");
    await page.goto("/models");
    await expect(page.getByText(/The catalog in this release prices/)).toBeVisible();
    await page.getByRole("button", { name: "Set a price" }).click();
    const dialog = page.getByRole("dialog", { name: "Set a price" });
    await dialog.getByLabel("Provider").fill("openai");
    await dialog.getByLabel("Model").fill(model);
    await dialog.getByLabel("Input, per token (USD)").fill("abc");
    await dialog.getByRole("button", { name: "Save the price" }).click();
    await expect(dialog.getByText("A decimal number, such as 0.0000025.")).toBeVisible();
    await dialog.getByLabel("Input, per token (USD)").fill("0.0000025");
    await dialog.getByRole("button", { name: "Save the price" }).click();
    await expect(dialog).toBeHidden();
    const row = page.getByRole("row").filter({ hasText: model });
    await expect(row).toContainText("$2.50");
    await expect(row).toContainText("catalog");
    await row.getByRole("button", { name: `Remove the price for openai ${model}` }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Remove", exact: true }).click();
    await expect(row).toHaveCount(0);
  });
});
