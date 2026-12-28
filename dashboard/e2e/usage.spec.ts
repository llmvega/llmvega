import { expect, test } from "@playwright/test";
import { admin, chat, person, signIn } from "./support";

test.describe("usage", () => {
  let email: string;
  test.beforeAll(async ({ request }) => {
    email = await person(request);
  });
  test.beforeEach(async ({ page }) => signIn(page, email));

  test("usage is totalled, broken down and filtered as chosen, and exported", async ({ page, request }) => {
    const team = await admin(request, "POST", "/admin/v1/teams", { name: `Usage team ${Date.now().toString(36)}` });
    const key = await admin(request, "POST", "/admin/v1/keys", { team_id: team.id, name: `usage-${Date.now().toString(36)}` });
    for (const model of ["gpt-4o", "gpt-4o", "gpt-4o", "claude-sonnet"]) expect((await chat(request, key.key, model)).status()).toBe(200);

    // Reached through a link that names the team, as other pages give.
    await page.goto(`/usage?team=${team.id}`);
    await expect(page.getByLabel("Filters").getByText(`Team: ${team.name}`)).toBeVisible();
    // Usage is recorded a moment after each request.
    await expect(async () => {
      await page.reload();
      await expect(page.getByTestId("usage-row-gpt-4o").getByRole("cell").nth(3)).toHaveText("3", { timeout: 1000 });
    }).toPass({ timeout: 15_000 });
    await expect(page.getByTestId("usage-row-claude-sonnet").getByRole("cell").nth(3)).toHaveText("1");
    // What caching saved, in money, beside the prompt tokens it read.
    await expect(page.getByText("Saved by caching")).toBeVisible();
    await expect(page.getByText(/prompt tokens read from cache/)).toBeVisible();

    // By key, named rather than by id, linking to the key.
    await page.getByLabel("Broken down by").click();
    await page.getByRole("option", { name: "Key", exact: true }).click();
    await expect(page.getByRole("link", { name: key.name })).toBeVisible();

    // A second filter narrows it further, and a filter can be taken off.
    await page.getByLabel("Only where").click();
    await page.getByRole("option", { name: "Model", exact: true }).click();
    await page.getByLabel("is", { exact: true }).fill("claude-sonnet");
    await page.getByRole("button", { name: "Add the filter" }).click();
    await expect(page).toHaveURL(/model_group=claude-sonnet/);
    await expect(page.getByTestId(`usage-row-${key.id}`).getByRole("cell").nth(3)).toHaveText("1");
    await page.getByRole("button", { name: "Remove the filter Model claude-sonnet" }).click();
    await expect(page.getByTestId(`usage-row-${key.id}`).getByRole("cell").nth(3)).toHaveText("4");

    // The same, exported as CSV.
    await page.getByRole("button", { name: "Export as CSV" }).click();
    const download = page.getByRole("link", { name: /Download the CSV/ });
    await expect(download).toBeVisible({ timeout: 15_000 });
    const csv = await (await page.request.get((await download.getAttribute("href"))!)).text();
    expect(csv.split("\n")[0]).toContain("key");
    expect(csv).toContain(key.id);
  });

  test("a range must run forwards", async ({ page }) => {
    await page.goto("/usage");
    await page.getByLabel("When").click();
    await page.getByRole("option", { name: "Between dates" }).click();
    await page.getByLabel("From").fill("2026-05-10");
    await page.getByLabel("To").fill("2026-05-01");
    await expect(page.getByText("Choose a start no later than the end")).toBeVisible();
  });
});
