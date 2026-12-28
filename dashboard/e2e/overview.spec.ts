import { expect, test } from "@playwright/test";
import { admin, chat, freshEmail, GATEWAY, MASTER, person, signIn } from "./support";

test("the overview totals this month's requests and names the top models and keys", async ({ page, request }) => {
  const email = await person(request);
  const name = freshEmail("top").split("@")[0]!;
  const made = await admin(request, "POST", "/admin/v1/keys", { name });
  for (let i = 0; i < 25; i++) expect((await chat(request, made.key, "claude-sonnet")).status()).toBe(200);
  await signIn(page, email);
  await expect(async () => {
    await page.reload();
    await expect(page.getByRole("link", { name, exact: true })).toBeVisible({ timeout: 1000 });
  }).toPass({ timeout: 20_000 });
  await expect(page.getByRole("cell", { name: "claude-sonnet" })).toBeVisible();
  await expect(page.getByText("Requests this month")).toBeVisible();
  // The key's row links to its page.
  await page.getByRole("link", { name, exact: true }).click();
  await expect(page.getByRole("heading", { name })).toBeVisible();
});

test("deployments that fail their health check are named", async ({ page, request }) => {
  const email = await person(request);
  const resp = await request.post(`${GATEWAY}/admin/v1/deployments/health:check`, { headers: { authorization: `Bearer ${MASTER}` } });
  expect(resp.ok()).toBeTruthy();
  await signIn(page, email);
  // Other tests add deployments of their own, so only these are certain.
  const summary = page.getByTestId("health-summary");
  await expect(summary).toContainText(/\d+ down/);
  await expect(summary).toContainText(/\d+ healthy/);
  await expect(page.getByText("broken-a", { exact: true })).toBeVisible();
  await expect(page.getByText("gpt-4o-a", { exact: true })).toHaveCount(0);
});
