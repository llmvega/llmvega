import { expect, test, type Page } from "@playwright/test";
import { admin, chat, freshEmail, person, signIn } from "./support";

/** Creates a key through the dashboard and returns its secret, read from the one-time reveal. */
async function createKey(page: Page, name: string, models: string[]) {
  await page.goto("/keys");
  await page.getByRole("button", { name: "Create a key" }).first().click();
  const dialog = page.getByRole("dialog", { name: "Create a key" });
  await dialog.getByLabel("Name").fill(name);
  for (const m of models) {
    await dialog.getByLabel("Models", { exact: true }).fill(m);
    await dialog.getByLabel("Models", { exact: true }).press("Enter");
  }
  await dialog.getByRole("button", { name: "Create the key" }).click();
  const reveal = page.getByRole("dialog", { name: "Your new key" });
  const secret = (await reveal.getByTestId("secret").textContent())!.trim();
  expect(secret).toMatch(/^sk-lv-[0-9A-Za-z]{43}$/);
  await expect(reveal.getByRole("button", { name: "Done" })).toBeDisabled();
  await reveal.getByRole("checkbox", { name: "I have stored the secret" }).check();
  await reveal.getByRole("button", { name: "Done" }).click();
  await expect(reveal).toBeHidden();
  return secret;
}

async function row(page: Page, name: string) {
  await page.goto("/keys");
  return page.getByRole("row").filter({ has: page.getByRole("link", { name, exact: true }) });
}

async function act(page: Page, name: string, item: string, confirm: string) {
  const r = await row(page, name);
  await r.getByRole("button", { name: `Actions for ${name}` }).click();
  await page.getByRole("menuitem", { name: item }).click();
  await page.getByRole("alertdialog").getByRole("button", { name: confirm, exact: true }).click();
  await expect(page.getByRole("alertdialog")).toBeHidden();
}

test.describe("keys", () => {
  let email: string;
  test.beforeAll(async ({ request }) => {
    email = await person(request);
  });
  test.beforeEach(async ({ page }) => signIn(page, email));

  test("a key made here works at once, for the models it was given", async ({ page, request }) => {
    const name = freshEmail("svc").split("@")[0]!;
    const secret = await createKey(page, name, ["gpt-4o"]);
    expect((await chat(request, secret, "gpt-4o")).status()).toBe(200);
    expect((await chat(request, secret, "claude-sonnet")).status()).toBe(403);

    // It is listed, without its secret, and found by part of its name, in any case, or its prefix.
    const r = await row(page, name);
    await expect(r).toContainText("Active");
    await expect(r).toContainText("gpt-4o");
    await expect(page.getByText(secret)).toHaveCount(0);
    await page.getByLabel(/Find a key/).fill(name.slice(4).toUpperCase());
    await page.getByRole("button", { name: "Find" }).click();
    await expect(page.getByRole("link", { name, exact: true })).toBeVisible();
    await page.getByLabel(/Find a key/).fill(secret.slice(0, 10));
    await page.getByRole("button", { name: "Find" }).click();
    await expect(page.getByRole("link", { name, exact: true })).toBeVisible();
    await page.getByLabel(/Find a key/).fill("no-such-key-name");
    await page.getByRole("button", { name: "Find" }).click();
    await expect(page.getByText("No key matches")).toBeVisible();
  });

  test("editing a key changes what it may do", async ({ page, request }) => {
    const name = freshEmail("edit").split("@")[0]!;
    const secret = await createKey(page, name, ["gpt-4o"]);
    await page.getByRole("link", { name, exact: true }).click();
    await expect(page.getByRole("heading", { name })).toBeVisible();
    await page.getByRole("button", { name: "Edit", exact: true }).click();
    await page.getByLabel("Models", { exact: true }).fill("claude-sonnet");
    await page.getByLabel("Models", { exact: true }).press("Enter");
    await page.getByLabel("Name").fill(`${name}-renamed`);
    await page.getByRole("button", { name: "Save" }).click();
    await expect(page.getByRole("heading", { name: `${name}-renamed` })).toBeVisible();
    await expect(page.getByText("gpt-4o, claude-sonnet")).toBeVisible();
    expect((await chat(request, secret, "claude-sonnet")).status()).toBe(200);

    // A mistake is caught before it is sent.
    await page.getByRole("button", { name: "Edit", exact: true }).click();
    await page.getByLabel("Metadata").fill("{not json");
    await page.getByRole("button", { name: "Save" }).click();
    await expect(page.getByText(/Must be a JSON object/)).toBeVisible();
  });

  test("a blocked key is refused until unblocked", async ({ page, request }) => {
    const name = freshEmail("block").split("@")[0]!;
    const secret = await createKey(page, name, []);
    await act(page, name, "Block", "Block");
    await expect(await row(page, name)).toContainText("Blocked");
    expect((await chat(request, secret, "gpt-4o")).status()).toBe(401);
    await act(page, name, "Unblock", "Unblock");
    await expect(await row(page, name)).toContainText("Active");
    expect((await chat(request, secret, "gpt-4o")).status()).toBe(200);
  });

  test("rotating gives a new secret and retires the old one", async ({ page, request }) => {
    const name = freshEmail("rotate").split("@")[0]!;
    const old = await createKey(page, name, []);
    const r = await row(page, name);
    await r.getByRole("button", { name: `Actions for ${name}` }).click();
    await page.getByRole("menuitem", { name: "Rotate" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Rotate", exact: true }).click();
    const reveal = page.getByRole("dialog", { name: "The key's new secret" });
    const fresh = (await reveal.getByTestId("secret").textContent())!.trim();
    expect(fresh).not.toBe(old);
    await reveal.getByRole("checkbox", { name: "I have stored the secret" }).check();
    await reveal.getByRole("button", { name: "Done" }).click();
    expect((await chat(request, fresh, "gpt-4o")).status()).toBe(200);
    expect((await chat(request, old, "gpt-4o")).status()).toBe(401);
  });

  test("a deleted key stops working and is shown only when asked for", async ({ page, request }) => {
    const name = freshEmail("delete").split("@")[0]!;
    const secret = await createKey(page, name, []);
    await act(page, name, "Delete", "Delete");
    await expect(page.getByRole("link", { name, exact: true })).toHaveCount(0);
    expect((await chat(request, secret, "gpt-4o")).status()).toBe(401);
    await page.getByLabel("Show deleted keys").check();
    const r = page.getByRole("row").filter({ has: page.getByRole("link", { name, exact: true }) });
    await expect(r).toContainText("Deleted");
    await expect(r.getByRole("button", { name: `Actions for ${name}` })).toHaveCount(0);
  });

  test("a key's page shows what it spent", async ({ page, request }) => {
    const name = freshEmail("spend").split("@")[0]!;
    const secret = await createKey(page, name, []);
    for (let i = 0; i < 3; i++) expect((await chat(request, secret, "gpt-4o")).status()).toBe(200);
    await page.getByRole("link", { name, exact: true }).click();
    // The link navigates in the page; reloading before it lands would reload the list.
    await expect(page).toHaveURL(/\/keys\/[0-9a-f-]{36}$/);
    // Usage is written in batches, so give it a moment.
    await expect(async () => {
      await page.reload();
      await expect(page.getByTestId("key-spend-total")).toContainText("over 3 requests", { timeout: 1000 });
    }).toPass({ timeout: 20_000 });
  });

  test("a key can be made for someone else, who it then acts as", async ({ page, request }) => {
    const theirs = freshEmail("owner");
    const them = await admin(request, "POST", "/admin/v1/users", { email: theirs, name: "Grace Hopper" });
    const name = freshEmail("for-grace").split("@")[0]!;

    await page.goto("/keys");
    await page.getByRole("button", { name: "Create a key" }).first().click();
    const dialog = page.getByRole("dialog", { name: "Create a key" });
    await dialog.getByLabel("Name").fill(name);
    await dialog.getByLabel("Belongs to").click();
    await page.getByRole("option", { name: "Someone else" }).click();
    // Managing the gateway is offered only for one's own keys.
    await expect(dialog.getByLabel("Manage the gateway")).toHaveCount(0);
    await dialog.getByRole("button", { name: "Create the key" }).click();
    await expect(dialog.getByText("Choose whose key it is.")).toBeVisible();
    await dialog.getByLabel("Person").fill("Grace Hop");
    await dialog.getByLabel("Which one").click();
    await page.getByRole("option", { name: `Grace Hopper · ${theirs}` }).click();
    await dialog.getByRole("button", { name: "Create the key" }).click();
    const reveal = page.getByRole("dialog", { name: "Your new key" });
    await reveal.getByRole("checkbox", { name: "I have stored the secret" }).check();
    await reveal.getByRole("button", { name: "Done" }).click();

    const made = (await admin(request, "GET", `/admin/v1/keys?name=${name}`)).data;
    expect(made.map((k: { user_id: string }) => k.user_id)).toEqual([them.id]);
  });
});
