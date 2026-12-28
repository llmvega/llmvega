import { expect, test } from "@playwright/test";
import { admin, freshEmail, GATEWAY, invite, PASSWORD, person, signIn } from "./support";

test("someone signed out is sent to sign in, and back to where they were", async ({ page, request }) => {
  const email = await person(request);
  await page.goto("/keys");
  await expect(page).toHaveURL(/\/login\?return_to=%2Fkeys$/);
  await page.getByLabel("Email").fill(email);
  await page.getByLabel("Password").fill(PASSWORD);
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page).toHaveURL(/\/keys$/);
  await expect(page.getByRole("heading", { name: "Keys" })).toBeVisible();
});

test("a wrong password is refused without saying which part was wrong", async ({ page, request }) => {
  const email = await person(request);
  await page.goto("/login");
  await page.getByLabel("Email").fill(email);
  await page.getByLabel("Password").fill("not the password at all");
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page.getByRole("alert").filter({ hasText: "wrong" })).toHaveText("The email or password is wrong.");
  await expect(page.getByLabel("Password")).toHaveValue("");
  await page.getByLabel("Email").fill(freshEmail("nobody"));
  await page.getByLabel("Password").fill("not the password at all");
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page.getByRole("alert").filter({ hasText: "wrong" })).toHaveText("The email or password is wrong.");
});

test("the form says what is missing before asking the gateway", async ({ page }) => {
  await page.goto("/login");
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page.getByText("Enter your email address.")).toBeVisible();
  await expect(page.getByText("Enter your password.")).toBeVisible();
});

test("an invitation creates the account and signs the person in", async ({ page, request }) => {
  const email = freshEmail("invitee");
  const token = await invite(request, email);
  await page.goto(`/accept-invitation?token=${token}`);
  await expect(page.getByText(email)).toBeVisible();
  await page.getByLabel("Your name").fill("Ada Lovelace");
  await page.getByLabel("Choose a password").fill("short");
  await page.getByLabel("Confirm the password").fill("different");
  await page.getByRole("button", { name: "Create the account" }).click();
  await expect(page.getByText("At least 12 characters.")).toBeVisible();
  await expect(page.getByText("The passwords do not match.")).toBeVisible();
  // The gateway's own policy, in its own words.
  await page.getByLabel("Choose a password").fill("password1234");
  await page.getByLabel("Confirm the password").fill("password1234");
  await page.getByRole("button", { name: "Create the account" }).click();
  await expect(page.getByRole("alert").filter({ hasText: "common" })).toContainText(/too common/);
  await page.getByLabel("Choose a password").fill(PASSWORD);
  await page.getByLabel("Confirm the password").fill(PASSWORD);
  await page.getByRole("button", { name: "Create the account" }).click();
  await expect(page.getByRole("heading", { name: "Overview" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Account" })).toContainText("Ada Lovelace");

  // It worked once, so it does not work again.
  await page.goto(`/accept-invitation?token=${token}`);
  await expect(page.getByText(/This invitation is not valid/)).toBeVisible();
});

test("signing out ends the session for every page", async ({ page, request }) => {
  const email = await person(request);
  await signIn(page, email);
  await page.getByRole("button", { name: "Account" }).click();
  await page.getByRole("menuitem", { name: "Sign out" }).click();
  await expect(page).toHaveURL(/\/login$/);
  await page.goto("/keys");
  await expect(page).toHaveURL(/\/login\?return_to=%2Fkeys$/);
  const session = await page.request.get("/auth/session");
  expect(session.status()).toBe(401);
});

test("links without their tokens say so", async ({ page }) => {
  await page.goto("/reset-password");
  await expect(page.getByText(/has no reset token/)).toBeVisible();
  await page.goto("/accept-invitation");
  await expect(page.getByText(/has no invitation token/)).toBeVisible();
  await page.goto("/accept-invitation?token=lvi_nonsense");
  await expect(page.getByText(/This invitation is not valid/)).toBeVisible();
});

test("pages cannot be framed and keep to their own origin", async ({ request }) => {
  for (const path of ["/login", "/keys"]) {
    const resp = await request.get(path);
    expect(resp.headers()["x-frame-options"]).toBe("DENY");
    expect(resp.headers()["content-security-policy"]).toContain("frame-ancestors 'none'");
    expect(resp.headers()["content-security-policy"]).toContain("connect-src 'self'");
  }
});

test("pages run only the scripts they were sent, by a nonce made for each response", async ({ page, request }) => {
  const policy = async () => (await request.get("/login")).headers()["content-security-policy"] ?? "";
  const first = await policy();
  const scripts = /script-src ([^;]*)/.exec(first)?.[1] ?? "";
  expect(scripts).toMatch(/'nonce-[A-Za-z0-9+/=]{20,}'/);
  expect(scripts).not.toContain("'unsafe-inline'");
  expect(await policy()).not.toBe(first);
  // Next.js's own scripts carry it, so the page still works.
  const blocked: string[] = [];
  page.on("console", (m) => {
    if (m.type() === "error" && /Content Security Policy/i.test(m.text())) blocked.push(m.text());
  });
  await page.goto("/login");
  await expect(page.getByRole("button", { name: /sign in/i }).first()).toBeVisible();
  expect(blocked).toEqual([]);
});

test("the gateway sees the browser's real address, never one the browser makes up", async ({ request }) => {
  // A key's allowed addresses apply to the management API too, which makes the address visible.
  // `/admin/v1/me` needs a key with an administrative scope, which must belong to a person.
  const email = await person(request);
  const users = await admin(request, "GET", `/admin/v1/users?q=${encodeURIComponent(email)}`);
  const user_id = users.data[0].id as string;
  const key = (allowed: string) =>
    admin(request, "POST", "/admin/v1/keys", { name: freshEmail("ip"), user_id, scopes: ["admin:read"], allowed_ips: [allowed] });
  const elsewhere = await key("203.0.113.66/32");
  const local = await key("127.0.0.1/32");
  const me = (key: string, forwarded?: string) =>
    request.get("/admin/v1/me", { headers: { authorization: `Bearer ${key}`, ...(forwarded ? { "x-forwarded-for": forwarded } : {}) } });

  // Claiming the allowed address does not help: the dashboard passes on where the request came from.
  expect((await me(elsewhere.key, "203.0.113.66")).status()).toBe(403);
  expect((await me(elsewhere.key, "198.51.100.1, 203.0.113.66")).status()).toBe(403);
  // And that is this machine, as the gateway sees it through the dashboard.
  expect((await me(local.key)).status()).toBe(200);
  expect((await me(local.key, "203.0.113.66")).status()).toBe(200);
});

test("people change their own password, seeing the rules before they choose", async ({ page, request }) => {
  const email = await person(request);
  await signIn(page, email);
  await page.getByRole("button", { name: "Account" }).click();
  await page.getByRole("menuitem", { name: "Change password" }).click();
  await expect(page.getByRole("heading", { name: "Change password" })).toBeVisible();

  const rules = page.getByRole("list", { name: "Password rules" });
  await expect(rules.locator('[data-rule="length"]')).toHaveAttribute("data-met", "false");
  await page.getByLabel("New password", { exact: true }).fill("another long passphrase 7");
  await expect(rules.locator('[data-rule="length"]')).toHaveAttribute("data-met", "true");
  await expect(rules.locator('[data-rule="variety"]')).toHaveAttribute("data-met", "true");
  await expect(rules.locator('[data-rule="common"]')).toHaveAttribute("data-met", "unknown");

  // The current password is asked for, so a session left open is not enough.
  await page.getByLabel("Current password").fill("not the password at all");
  await page.getByLabel("Confirm the new password").fill("another long passphrase 7");
  await page.getByRole("button", { name: "Change the password" }).click();
  await expect(page.getByRole("alert").filter({ hasText: "wrong" })).toContainText("current password is wrong");

  await page.getByLabel("Current password").fill(PASSWORD);
  await page.getByLabel("New password", { exact: true }).fill("another long passphrase 7");
  await page.getByLabel("Confirm the new password").fill("another long passphrase 7");
  await page.getByRole("button", { name: "Change the password" }).click();
  await expect(page.getByText("Your password is changed.")).toBeVisible();

  // This browser stays signed in; the new password is the one that works from now on.
  await page.goto("/keys");
  await expect(page.getByRole("heading", { name: "Keys" })).toBeVisible();
  const login = (password: string) => request.post(`${GATEWAY}/auth/login`, { data: { email, password } });
  expect((await login(PASSWORD)).status()).toBe(401);
  expect((await login("another long passphrase 7")).ok()).toBeTruthy();
});
