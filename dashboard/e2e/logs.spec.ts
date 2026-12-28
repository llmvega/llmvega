import { expect, test, type APIRequestContext } from "@playwright/test";
import { admin, GATEWAY, person, signIn } from "./support";

const unique = (what: string) => `${what}-${Date.now().toString(36)}`;

/** A chat request in a session, with a tag. */
function ask(request: APIRequestContext, key: string, model: string, session: string, tag: string) {
  return request.post(`${GATEWAY}/v1/chat/completions`, {
    headers: { authorization: `Bearer ${key}`, "x-llmvega-session-id": session, "x-llmvega-tags": tag },
    data: { model, messages: [{ role: "user", content: "hello from the request log tests" }] },
  });
}

test.describe("logs, audit and health", () => {
  let email: string;
  test.beforeAll(async ({ request }) => {
    email = await person(request);
  });
  test.beforeEach(async ({ page }) => signIn(page, email));

  test("requests are listed, narrowed, opened with what was sent, and grouped by session", async ({ page, request }) => {
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("logged") });
    const session = unique("session");
    const tag = unique("tag");
    expect((await ask(request, key.key, "gpt-4o", session, tag)).status()).toBe(200);
    expect((await ask(request, key.key, "gpt-4o", session, tag)).status()).toBe(200);
    expect((await ask(request, key.key, "broken", session, tag)).status()).not.toBe(200);

    // Reached from the key's own page.
    await page.goto(`/keys/${key.id}`);
    await page.getByRole("navigation", { name: "Related" }).getByRole("link", { name: "Its requests" }).click();
    await expect(page.getByLabel("Filters in use").getByText(`Key: ${key.name}`)).toBeVisible();
    // Requests are on the record a moment after they end.
    const rows = page.locator('[data-testid^="request-"]');
    await expect(async () => {
      await page.reload();
      await expect(rows).toHaveCount(3, { timeout: 1000 });
    }).toPass({ timeout: 15_000 });
    await expect(rows.filter({ hasText: "Failed" })).toHaveCount(1);

    // Only those that failed.
    await page.getByLabel("Only where").click();
    await page.getByRole("option", { name: "Outcome", exact: true }).click();
    await page.getByLabel("is", { exact: true }).click();
    await page.getByRole("option", { name: "Failed" }).click();
    await page.getByRole("button", { name: "Add the filter" }).click();
    await expect(page).toHaveURL(/status=error/);
    await expect(rows).toHaveCount(1);

    // Opened: why it failed, and what was sent.
    await rows.first().getByRole("link").first().click();
    await expect(page.getByRole("heading", { name: "broken" })).toBeVisible();
    await expect(page.getByText("What went wrong")).toBeVisible();
    await expect(page.getByRole("region", { name: "Request", exact: true })).toContainText("hello from the request log tests");

    // Its session gathers every request in it.
    await page.getByRole("link", { name: session }).click();
    await expect(page.getByRole("heading", { name: `Session ${session}` })).toBeVisible();
    await expect(rows).toHaveCount(3);
    await expect(page.getByText("1 failed", { exact: true })).toBeVisible();

    // A tag opens the requests made under it.
    await rows.filter({ hasNotText: "Failed" }).first().getByRole("link").first().click();
    await expect(page.getByRole("region", { name: "Response", exact: true })).toBeVisible();
    await page.getByRole("link", { name: tag }).click();
    await expect(page.getByLabel("Filters in use").getByText(`Tag: ${tag}`)).toBeVisible();
    await expect(rows).toHaveCount(3);
  });

  test("requests are found by what was said in them", async ({ page, request }) => {
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("said") });
    const word = unique("zebra");
    const send = (content: string) =>
      request.post(`${GATEWAY}/v1/chat/completions`, {
        headers: { authorization: `Bearer ${key.key}` },
        data: { model: "gpt-4o", messages: [{ role: "user", content }] },
      });
    expect((await send(`tell me about the ${word} please`)).status()).toBe(200);
    expect((await send("something else entirely")).status()).toBe(200);

    await page.goto(`/logs?key_id=${key.id}`);
    const rows = page.locator('[data-testid^="request-"]');
    await expect(async () => {
      await page.reload();
      await expect(rows).toHaveCount(2, { timeout: 1000 });
    }).toPass({ timeout: 15_000 });

    // In any case; kept in the address, and taken off again.
    await page.getByLabel("Search what was said").fill(word.toUpperCase());
    await page.getByRole("button", { name: "Search", exact: true }).click();
    await expect(page).toHaveURL(/said=/);
    await expect(rows).toHaveCount(1);
    await expect(page.getByLabel("Filters in use").getByText(`Said: “${word.toUpperCase()}”`)).toBeVisible();
    await rows.first().getByRole("link").first().click();
    await expect(page.getByRole("region", { name: "Request", exact: true })).toContainText(word);
    await page.goBack();
    await page.getByRole("button", { name: "Stop searching what was said" }).click();
    await expect(rows).toHaveCount(2);

    // Too short to search, and not over any time at all.
    await page.getByLabel("Search what was said").fill("ze");
    await expect(page.getByText("At least 3 characters.")).toBeVisible();
    await expect(page.getByRole("button", { name: "Search", exact: true })).toBeDisabled();
    await page.getByLabel("When").click();
    await page.getByRole("option", { name: "Any time" }).click();
    await expect(page.getByLabel("Search what was said")).toBeDisabled();
  });

  test("the audit log shows who changed what, field by field", async ({ page, request }) => {
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("audited") });
    const renamed = `${key.name}-renamed`;
    await page.goto(`/keys/${key.id}`);
    await page.getByRole("button", { name: "Edit", exact: true }).click();
    await page.getByLabel("Name").fill(renamed);
    await page.getByRole("button", { name: "Save" }).click();
    await expect(page.getByRole("heading", { name: renamed })).toBeVisible();

    await page.getByRole("navigation", { name: "Related" }).getByRole("link", { name: "Its history" }).click();
    await expect(page.getByLabel("Filters in use").getByText(`About Key ${renamed}`)).toBeVisible();
    const rows = page.locator('[data-testid^="audit-"]');
    await expect(rows).toHaveCount(2);
    // Newest first: the person's change, then the master key's.
    await expect(rows.nth(0)).toContainText("keys.update");
    await expect(rows.nth(0)).toContainText(email);
    await expect(rows.nth(1)).toContainText("The master key");
    await expect(rows.nth(1)).toContainText("Made");

    // Narrowed to what was done: making keys, of which this was one.
    await page.getByLabel("What was done").click();
    await page.getByRole("option", { name: "Keys", exact: true }).click();
    await expect(page).toHaveURL(/action=keys/);
    await expect(rows).toHaveCount(2);

    // Opened, it shows the field that changed, before and after.
    await rows.nth(0).getByRole("link").click();
    await expect(page.getByRole("heading", { name: "keys.update" })).toBeVisible();
    const name = page.getByRole("row").filter({ has: page.getByRole("cell", { name: "name", exact: true }) });
    await expect(name).toContainText(key.name);
    await expect(name).toContainText(renamed);
    await page.getByRole("link", { name: `Key ${renamed}` }).click();
    await expect(page).toHaveURL(new RegExp(`/keys/${key.id}$`));
  });

  test("a thing with no page of its own is named by what the audit log recorded of it", async ({ page, request }) => {
    const name = unique("audited-credential");
    const credential = await admin(request, "POST", "/admin/v1/credentials", { name, provider: "openai", api_key: "mock-key" });
    await admin(request, "DELETE", `/admin/v1/credentials/${credential.id}`);
    await page.goto(`/audit?object_id=${credential.id}`);
    await expect(page.getByLabel("Filters in use").getByText(`About Credential ${name}`)).toBeVisible();
    const rows = page.locator('[data-testid^="audit-"]');
    await expect(rows).toHaveCount(2);
    // Gone now, it is still named: the removal recorded what it was.
    for (const i of [0, 1]) await expect(rows.nth(i)).toContainText(`Credential ${name}`);
    await expect(page.getByText(credential.id)).toHaveCount(0);
  });

  test("health shows the instance, its services, and every deployment", async ({ page, request }) => {
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("health") });
    expect((await ask(request, key.key, "broken", unique("s"), unique("t"))).status()).not.toBe(200);

    await page.goto("/health");
    await expect(page.getByTestId("service-database")).toContainText("Up");
    await expect(page.getByTestId("service-routing_state")).toContainText("Up");
    await expect(page.getByTestId("usage-records")).toBeVisible();
    const deployment = page.getByTestId("deployment-gpt-4o-a");
    await expect(deployment).toBeVisible();

    await page.getByRole("button", { name: "Check every deployment now" }).click();
    await expect(deployment).toContainText("Passed");
    await expect(page.getByTestId("deployment-broken-a")).toContainText("Failed");

    // Every instance, this one up; and each deployment's checks kept as its history.
    await expect(page.getByRole("row").filter({ hasText: "(this one)" })).toContainText("Up");
    await deployment.getByRole("button", { name: /^History of/ }).click();
    const dialog = page.getByRole("dialog");
    await expect(dialog.getByTestId("history-summary")).toContainText(/\d+ checks?, 0 failed/);
    await expect(dialog.getByTestId("history-check").first()).toContainText("Passed");
    await page.keyboard.press("Escape");
    await page.getByTestId("deployment-broken-a").getByRole("button", { name: /^History of/ }).click();
    await expect(dialog.getByTestId("history-check").first()).toContainText("Failed");
    await dialog.getByRole("combobox", { name: "Over" }).click();
    await page.getByRole("option", { name: "Last 7 days" }).click();
    await expect(dialog.getByTestId("history-summary")).toContainText("failed");
    await page.keyboard.press("Escape");

    // How requests failed, each opening those requests.
    await expect(async () => {
      await page.reload();
      await expect(page.getByRole("list", { name: "Failures" })).toBeVisible({ timeout: 1000 });
    }).toPass({ timeout: 15_000 });
    await page.getByRole("list", { name: "Failures" }).getByRole("link").first().click();
    await expect(page).toHaveURL(/\/logs\?status=error/);
  });

  test("an instance is drained and resumed from the health page, and says so at /readyz", async ({ page, request }) => {
    const ready = async () => (await request.get(`${GATEWAY}/readyz`)).status();
    expect(await ready()).toBe(200);
    await page.goto("/health");
    const row = page.getByRole("row").filter({ hasText: "(this one)" });
    await expect(row).toContainText("Up");

    await row.getByRole("button", { name: "Drain" }).click();
    const confirm = page.getByRole("alertdialog");
    await expect(confirm).toContainText("stays drained until resumed");
    await confirm.getByRole("button", { name: "Drain", exact: true }).click();
    await expect(confirm).toBeHidden();
    await expect(row.getByRole("button", { name: "Resume" })).toBeVisible();
    // No longer ready, so a load balancer sends it nothing new; what reaches it is still answered.
    await expect.poll(ready).toBe(503);
    const listed = await admin(request, "GET", "/admin/v1/instances");
    expect(listed.data.find((i: { this: boolean }) => i.this).drain_requested).toBe(true);

    await row.getByRole("button", { name: "Resume" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Resume", exact: true }).click();
    await expect(row.getByRole("button", { name: "Drain" })).toBeVisible();
    await expect.poll(ready).toBe(200);
  });
});
