import { expect, test } from "@playwright/test";
import { admin, GATEWAY, MASTER, person, signIn } from "./support";

test.describe("routing and caching", () => {
  let email: string;
  test.beforeAll(async ({ request }) => {
    email = await person(request);
  });
  test.beforeEach(async ({ page }) => signIn(page, email));

  test("routing settings are changed while running, checked, and put back to the file's", async ({ page, request }) => {
    await page.goto("/routing");
    await expect(page.getByTestId("routing-source")).toContainText("Configuration file");
    await expect(page.getByLabel("Retries", { exact: true })).toHaveValue("0");

    // Checked before saving.
    await page.getByLabel("Longest wait").fill("0");
    await page.getByLabel("First wait").fill("10");
    await page.getByRole("button", { name: "Save" }).click();
    await expect(page.getByText("At least the first wait.")).toBeVisible();
    await page.getByLabel("Longest wait").fill("100");

    // A fallback for a group that never fails, and round robin.
    await page.getByLabel("Strategy").click();
    await page.getByRole("option", { name: "Round robin" }).click();
    await page.locator("#r-fallbacks").getByRole("button", { name: "Add a list" }).click();
    await page.getByLabel("When a group fails: group 1").click();
    await page.getByRole("option", { name: "claude-sonnet" }).click();
    await page.locator("#r-fallbacks-0").fill("gpt-4o");
    await page.locator("#r-fallbacks-0").press("Enter");
    await expect(page.getByText(/Changes: .*fallbacks/)).toBeVisible();
    await page.getByRole("button", { name: "Save" }).click();
    await expect(page.getByTestId("routing-source")).toContainText("Changed here");

    const saved = await admin(request, "GET", "/admin/v1/router/settings");
    expect(saved.settings).toMatchObject({ strategy: "round-robin", retry_backoff_ms: 10, max_backoff_ms: 100, fallbacks: { "claude-sonnet": ["gpt-4o"] } });
    await page.reload();
    await expect(page.getByLabel("Strategy")).toContainText("Round robin");

    await page.getByRole("button", { name: "Use the file's settings" }).click();
    await expect(page.getByRole("alertdialog")).toContainText("fallbacks");
    await page.getByRole("alertdialog").getByRole("button", { name: "Go back" }).click();
    await expect(page.getByTestId("routing-source")).toContainText("Configuration file");
    expect((await admin(request, "GET", "/admin/v1/router/settings")).source).toBe("file");
  });

  test("an alias is added on the routing page and answers for its group", async ({ page, request }) => {
    const name = `old-${Date.now().toString(36)}`;
    const chat = (model: string) =>
      request.post(`${GATEWAY}/v1/chat/completions`, {
        headers: { authorization: `Bearer ${MASTER}` },
        data: { model, messages: [{ role: "user", content: "hi" }] },
      });
    expect((await chat(name)).status()).toBe(404);

    await page.goto("/routing");
    await page.getByRole("button", { name: "Add an alias" }).click();
    await page.getByLabel("Alias 1: name").fill("gpt-4o");
    await page.getByLabel("Alias 1: group").click();
    await page.getByRole("option", { name: "claude-sonnet" }).click();
    await page.getByRole("button", { name: "Save" }).click();
    await expect(page.getByRole("alert").filter({ hasText: "A model group is called `gpt-4o` already." })).toBeVisible();
    await page.getByLabel("Alias 1: name").fill(name);
    await expect(page.getByText(/Changes: .*model_group_alias/)).toBeVisible();
    await page.getByRole("button", { name: "Save" }).click();
    await expect(page.getByTestId("routing-source")).toContainText("Changed here");

    expect((await admin(request, "GET", "/admin/v1/router/settings")).settings.model_group_alias).toEqual({ [name]: "claude-sonnet" });
    expect((await chat(name)).status()).toBe(200);

    // Left out of the model list, still usable; then removed.
    await page.reload();
    await page.getByLabel("Alias 1: left out of the model list").check();
    await page.getByRole("button", { name: "Save" }).click();
    await expect.poll(async () => (await admin(request, "GET", "/admin/v1/router/settings")).settings.model_group_alias).toEqual({ [name]: { model: "claude-sonnet", hidden: true } });
    expect((await chat(name)).status()).toBe(200);
    await page.getByRole("button", { name: `Remove the alias ${name}` }).click();
    await page.getByRole("button", { name: "Save" }).click();
    await expect.poll(async () => (await admin(request, "GET", "/admin/v1/router/settings")).settings.model_group_alias ?? {}).toEqual({});
    expect((await chat(name)).status()).toBe(404);
    await admin(request, "DELETE", "/admin/v1/router/settings");
  });

  test("a cache is switched on while running, tried, cleared and put back", async ({ page, request }) => {
    await page.goto("/caching");
    await expect(page.getByTestId("cache-backend")).toHaveText("Off");
    await page.getByLabel("Cache answers").check();
    // Only requests that ask, so that other tests' requests are not answered from it.
    await page.getByLabel("Which requests").click();
    await page.getByRole("option", { name: "Only those that opt in" }).click();
    await page.getByRole("button", { name: "Try these settings" }).click();
    await expect(page.getByTestId("cache-tested")).toContainText("It works");
    await page.getByRole("button", { name: "Save" }).click();
    await expect(page.getByTestId("cache-backend")).toHaveText("In memory, on each instance");
    await expect(page.getByTestId("cache-source")).toContainText("Changed here");

    // A request that asks is answered from the cache the second time.
    const key = await admin(request, "POST", "/admin/v1/keys", { name: `cached-${Date.now().toString(36)}` });
    const ask = () =>
      request.post(`${GATEWAY}/v1/chat/completions`, {
        headers: { authorization: `Bearer ${key.key}` },
        data: { model: "gpt-4o", cache: { "use-cache": true }, messages: [{ role: "user", content: "the same question" }] },
      });
    expect((await ask()).status()).toBe(200);
    const again = await ask();
    expect(again.headers()["x-llmvega-cache-hit"]).toBe("true");
    const cacheKey = again.headers()["x-llmvega-cache-key"];
    expect(cacheKey).toBeTruthy();

    await page.getByRole("button", { name: "Check it works" }).click();
    await expect(page.getByTestId("cache-check")).toContainText("Working");

    // Thrown away by its key: the next asks a model again.
    await page.getByLabel("By key").fill(cacheKey!);
    await page.getByLabel("By key").press("Enter");
    await page.getByRole("button", { name: "Throw these away" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Throw away" }).click();
    await expect(page.getByText("1 answer thrown away")).toBeVisible();
    expect((await ask()).headers()["x-llmvega-cache-hit"]).not.toBe("true");

    await page.getByRole("button", { name: "Use the file's settings" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Go back" }).click();
    await expect(page.getByTestId("cache-backend")).toHaveText("Off");
    const after = await request.get(`${GATEWAY}/admin/v1/cache/settings`, { headers: { authorization: `Bearer ${MASTER}` } });
    expect((await after.json()).source).toBe("file");
  });
});
