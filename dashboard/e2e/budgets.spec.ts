import { expect, test } from "@playwright/test";
import { admin, chat, GATEWAY, person, signIn } from "./support";

const unique = (what: string) => `${what}-${Date.now().toString(36)}`;

test.describe("budgets and rate limits", () => {
  let email: string;
  test.beforeAll(async ({ request }) => {
    email = await person(request);
  });
  test.beforeEach(async ({ page }) => signIn(page, email));

  test("a budget applied to a key stops it once spent, and starts again when asked", async ({ page, request }) => {
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("budgeted") });
    const name = unique("Tiny budget");
    // The mock's models are not in the price catalog: priced here, its requests cost something.
    await admin(request, "PUT", "/admin/v1/pricing/overrides", { provider: "openai", model: "mock-claude", prices: { input_cost_per_token: "0.001" } });

    await page.goto("/budgets");
    await page.getByRole("button", { name: "Create a budget" }).first().click();
    const dialog = page.getByRole("dialog", { name: "Create a budget" });
    await dialog.getByLabel("Name").fill(name);
    await dialog.getByRole("button", { name: "Create the budget" }).click();
    await expect(dialog.getByText("Give a limit, an alert line, or both.")).toBeVisible();
    await dialog.getByLabel("Limit (USD)").fill("0.000001");
    await dialog.getByLabel("Alert at (USD)").fill("1");
    await dialog.getByRole("button", { name: "Create the budget" }).click();
    await expect(dialog.getByText("At most the limit.")).toBeVisible();
    await dialog.getByLabel("Alert at (USD)").fill("");
    await dialog.getByRole("button", { name: "Create the budget" }).click();
    await expect(page.getByRole("heading", { name })).toBeVisible();
    await expect(page.getByText("Every month")).toBeVisible();

    // Applied to the key, chosen by its name.
    await page.getByRole("button", { name: "Apply it" }).click();
    const apply = page.getByRole("dialog", { name: `Apply ${name}` });
    await apply.getByLabel("Key", { exact: true }).click();
    await page.getByRole("option", { name: key.name }).click();
    await apply.getByRole("button", { name: "Apply the budget" }).click();
    await expect(apply).toBeHidden();
    const row = page.getByTestId(`assignment-key-${key.id}`);
    await expect(row.getByRole("link", { name: key.name })).toBeVisible();

    // One request spends more than it allows; then the key is refused.
    expect((await chat(request, key.key, "claude-sonnet")).status()).toBe(200);
    await expect.poll(async () => (await chat(request, key.key, "claude-sonnet")).status(), { timeout: 10_000 }).not.toBe(200);
    await expect(row.getByRole("meter")).toHaveAttribute("aria-valuenow", /^(?!0$)/, { timeout: 20_000 });

    // A temporary increase lifts it for a while.
    await page.getByLabel("Add (USD)").fill("5");
    await page.getByLabel("For (days)").fill("2");
    await page.getByRole("button", { name: "Raise the limit" }).click();
    await expect(page.getByText(/\+\$5\.00 until/)).toBeVisible();
    await expect.poll(async () => (await chat(request, key.key, "claude-sonnet")).status(), { timeout: 10_000 }).toBe(200);
    await page.getByRole("button", { name: "End it now" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "End it" }).click();
    await expect.poll(async () => (await chat(request, key.key, "claude-sonnet")).status(), { timeout: 10_000 }).not.toBe(200);

    // Started again, the key works.
    await row.getByRole("button", { name: `Start ${key.name}'s window again` }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Start again" }).click();
    await expect.poll(async () => (await chat(request, key.key, "claude-sonnet")).status(), { timeout: 10_000 }).toBe(200);

    // The key's own page shows the budget on it.
    await page.goto(`/keys/${key.id}`);
    await expect(page.getByRole("region", { name: "Budgets" }).getByRole("link", { name })).toBeVisible();

    // Taken off, it limits nothing, and can then be deleted.
    await page.getByRole("region", { name: "Budgets" }).getByRole("link", { name }).click();
    // Just after the page loads, a click can come before the button is wired up: click until the
    // dialog opens.
    await expect(async () => {
      await page.getByRole("button", { name: "Delete", exact: true }).click();
      await expect(page.getByRole("alertdialog")).toBeVisible({ timeout: 1_000 });
    }).toPass({ timeout: 15_000 });
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete", exact: true }).click();
    await expect(page.locator("[data-sonner-toast]").filter({ hasText: "still applies to 1 thing" })).toBeVisible();
    await page.getByRole("alertdialog").getByRole("button", { name: "Cancel" }).click();
    await row.getByRole("button", { name: `Stop limiting ${key.name}` }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Stop", exact: true }).click();
    await expect(row).toHaveCount(0);
    await page.getByRole("button", { name: "Delete", exact: true }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete", exact: true }).click();
    await expect(page).toHaveURL(/\/budgets$/);
    await expect(page.getByRole("link", { name })).toHaveCount(0);
  });

  test("a budget is applied to a provider, a deployment and an access group from its page", async ({ page, request }) => {
    const name = unique("Shared budget");
    const budget = await admin(request, "POST", "/admin/v1/budgets", { name, max_budget: "1000" });
    const group = await admin(request, "POST", "/admin/v1/access_groups", { name: unique("group"), models: ["gpt-4o"] });
    await page.goto(`/budgets/${budget.id}`);

    async function apply(kind: string, label: string, option: string | RegExp) {
      await page.getByRole("button", { name: "Apply it" }).click();
      const dialog = page.getByRole("dialog", { name: `Apply ${name}` });
      await dialog.getByLabel("Applies to").click();
      await page.getByRole("option", { name: kind, exact: true }).click();
      await dialog.getByLabel(label, { exact: true }).click();
      await page.getByRole("option", { name: option, exact: typeof option === "string" }).first().click();
      await dialog.getByRole("button", { name: "Apply the budget" }).click();
      await expect(dialog).toBeHidden();
    }

    await apply("Provider", "Provider", "openai");
    const provider = page.getByTestId("assignment-provider-openai");
    await expect(provider).toContainText("Provider");
    await expect(provider).toContainText("$0.00 of $1,000.00");

    await apply("Deployment", "Deployment", /·/);
    await expect(page.locator('[data-testid^="assignment-deployment-"]')).toContainText("Deployment");

    await apply("Access group", "Access group", group.name);
    const grouped = page.getByTestId(`assignment-access_group-${group.id}`);
    await expect(grouped.getByRole("link", { name: group.name })).toBeVisible();

    // Taken off again, so the provider's routing is left as it was.
    await provider.getByRole("button", { name: "Stop limiting openai" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Stop", exact: true }).click();
    await expect(provider).toHaveCount(0);
  });

  test("a rate limit set on a key's page holds, shows its use, and can be changed", async ({ page, request }) => {
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("limited") });
    await page.goto(`/keys/${key.id}`);
    await page.getByRole("button", { name: "Set a rate limit" }).click();
    const dialog = page.getByRole("dialog", { name: "Set a rate limit on this key" });
    await dialog.getByRole("button", { name: "Set the limit" }).click();
    await expect(dialog.getByText("Set at least one limit.")).toBeVisible();
    await dialog.getByLabel("Requests a minute").fill("2");
    await dialog.getByRole("button", { name: "Set the limit" }).click();
    await expect(dialog).toBeHidden();

    const limits = page.getByRole("region", { name: "Rate limits" });
    await expect(limits).toContainText("2 requests a minute");
    await expect(limits.getByRole("meter")).toHaveAttribute("aria-valuenow", "0");
    expect((await chat(request, key.key, "gpt-4o")).status()).toBe(200);
    expect((await chat(request, key.key, "gpt-4o")).status()).toBe(200);
    expect((await chat(request, key.key, "gpt-4o")).status()).toBe(429);
    // Read live, without counting.
    await expect(limits.getByRole("meter")).toHaveAttribute("aria-valuenow", "2", { timeout: 10_000 });
    await expect(limits).toContainText("2 of 2 requests a minute");

    // Listed with every other limit, by the key's name; raised there.
    await page.goto("/rate-limits");
    await page.getByLabel("Show limits on").click();
    await page.getByRole("option", { name: "Key", exact: true }).click();
    const row = page.getByRole("row").filter({ has: page.getByRole("link", { name: key.name }) });
    await expect(row).toContainText("Firm");
    await row.getByRole("button", { name: "Actions for this limit" }).click();
    await page.getByRole("menuitem", { name: "Edit" }).click();
    const edit = page.getByRole("dialog", { name: "Edit the limit" });
    await edit.getByLabel("Requests a minute").fill("10");
    await edit.getByRole("button", { name: "Save" }).click();
    await expect(edit).toBeHidden();
    await expect(row).toContainText("10 requests a minute");
    expect((await chat(request, key.key, "gpt-4o")).status()).toBe(200);

    await row.getByRole("button", { name: "Actions for this limit" }).click();
    await page.getByRole("menuitem", { name: "Remove" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Remove", exact: true }).click();
    await expect(row).toHaveCount(0);
  });

  test("a session's requests are looked up on a limit that caps them", async ({ page, request }) => {
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("agent") });
    await page.goto(`/keys/${key.id}`);
    await page.getByRole("button", { name: "Set a rate limit" }).click();
    const dialog = page.getByRole("dialog", { name: "Set a rate limit on this key" });
    await dialog.getByLabel("Requests a session").fill("3");
    await dialog.getByRole("button", { name: "Set the limit" }).click();
    await expect(dialog).toBeHidden();

    const inSession = () =>
      request.post(`${GATEWAY}/v1/chat/completions`, {
        headers: { authorization: `Bearer ${key.key}`, "x-llmvega-session-id": "run-7" },
        data: { model: "gpt-4o", messages: [{ role: "user", content: "hello from the dashboard tests" }] },
      });
    expect((await inSession()).status()).toBe(200);
    expect((await inSession()).status()).toBe(200);

    const limits = page.getByRole("region", { name: "Rate limits" });
    await expect(limits).toContainText("3 requests a session (counted per session)");
    await limits.getByLabel(/Session ID for/).fill("run-7");
    await limits.getByRole("button", { name: "Look up" }).click();
    await expect(limits.getByRole("meter")).toHaveAttribute("aria-valuenow", "2");
    await expect(limits).toContainText("2 of 3 requests in this session");
    // Another session starts from nothing.
    await limits.getByLabel(/Session ID for/).fill("run-8");
    await limits.getByRole("button", { name: "Look up" }).click();
    await expect(limits).toContainText("0 of 3 requests in this session");
  });
});
