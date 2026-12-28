import { expect, request as http, test } from "@playwright/test";
import { admin, person, signIn } from "./support";

const unique = (what: string) => `${what}-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;

/** A 1×1 PNG. */
const PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwAEhQGAhKmMIQAAAABJRU5ErkJggg==", "base64");

/** A person who holds only `role` at `scope`: their instance role is taken away. */
async function scopedPerson(role: string | null, scope?: { type: "organization" | "team"; id: string; org?: string }) {
  // A context of its own: accepting an invitation signs in, and that session must not ride along.
  const request = await http.newContext();
  const email = await person(request, "viewer");
  const uid = (await admin(request, "GET", `/admin/v1/users?q=${encodeURIComponent(email)}`)).data[0].id as string;
  for (const b of (await admin(request, "GET", `/admin/v1/role_bindings?user_id=${uid}`)).data) await admin(request, "DELETE", `/admin/v1/role_bindings/${b.id}`);
  if (scope?.type === "organization" || scope?.org) await admin(request, "POST", `/admin/v1/organizations/${scope.org ?? scope.id}/members`, { user_id: uid });
  if (scope?.type === "team") await admin(request, "POST", `/admin/v1/teams/${scope.id}/members`, { user_id: uid });
  if (role && scope) await admin(request, "POST", "/admin/v1/role_bindings", { user_id: uid, role, scope_type: scope.type, scope_id: scope.id });
  await request.dispose();
  return { email, uid };
}

test.describe("the command palette, branding and what each role sees", () => {
  let owner: string;
  test.beforeAll(async ({ request }) => {
    owner = await person(request);
  });

  test("the command palette goes to pages and records, and changes the theme", async ({ page, request }) => {
    const org = await admin(request, "POST", "/admin/v1/organizations", { name: unique("Palette org") });
    const team = await admin(request, "POST", "/admin/v1/teams", { name: unique("palette-team"), organization_id: org.id });
    await signIn(page, owner);

    // A page, by a few of its letters, with the keyboard.
    await page.keyboard.press("ControlOrMeta+k");
    const box = page.getByRole("combobox", { name: "Search or jump to" });
    await expect(box).toBeFocused();
    await box.fill("rate lim");
    await expect(page.getByRole("option").first()).toContainText("Rate limits");
    await box.press("Enter");
    await expect(page).toHaveURL(/\/rate-limits$/);
    await expect(box).toBeHidden();

    // A record, found by name, moving down to it.
    await page.getByRole("button", { name: /Search or jump to/ }).click();
    await box.fill(team.name);
    const option = page.getByRole("option").filter({ hasText: team.name });
    await expect(option).toContainText("Team");
    await expect(page.getByRole("option").first()).toHaveAttribute("aria-selected", "true");
    const index = Number(await option.getAttribute("data-index"));
    for (let i = 0; i < index; i++) await box.press("ArrowDown");
    await expect(option).toHaveAttribute("aria-selected", "true");
    await box.press("Enter");
    await expect(page).toHaveURL(new RegExp(`/teams/${team.id}$`));
    await expect(page.getByRole("heading", { name: team.name })).toBeVisible();

    // `/` opens it too, when not typing somewhere; an action changes the theme.
    await page.locator("main").click({ position: { x: 5, y: 5 } });
    await page.keyboard.press("/");
    await box.fill("dark theme");
    await box.press("Enter");
    await expect(page.locator("html")).toHaveClass(/dark/);
    await page.keyboard.press("ControlOrMeta+k");
    await box.fill("light theme");
    await box.press("Enter");
    await expect(page.locator("html")).not.toHaveClass(/dark/);

    // Escape closes it; nothing matching says so.
    await page.keyboard.press("ControlOrMeta+k");
    await box.fill("qqqqzzzz");
    await expect(page.getByText("Nothing matches.")).toBeVisible();
    await box.press("Escape");
    await expect(box).toBeHidden();
  });

  test("branding is set in settings and shown everywhere, the sign-in page too, then taken off", async ({ page, browser }) => {
    const name = unique("Acme AI");
    await signIn(page, owner);
    await page.goto("/settings");
    const card = page.locator("#branding");
    await card.getByLabel("Name").fill(name);
    await card.getByLabel("Colour", { exact: true }).fill("green");
    await expect(card.getByText("A colour as #rrggbb.")).toBeVisible();
    await expect(card.getByRole("button", { name: "Save" })).toBeDisabled();
    await card.getByLabel("Colour", { exact: true }).fill("#0a7d4f");
    await card.locator('input[type="file"]').setInputFiles({ name: "notes.txt", mimeType: "text/plain", buffer: Buffer.from("hi") });
    await expect(card.getByText("Choose a PNG, JPEG or WebP image.")).toBeVisible();
    await card.locator('input[type="file"]').setInputFiles({ name: "logo.png", mimeType: "image/png", buffer: PNG });
    await expect(card.getByTestId("brand-preview").getByRole("img", { name: "The logo" })).toBeVisible();
    await expect(card.getByTestId("brand-preview")).toContainText(name);
    await card.getByRole("button", { name: "Save" }).click();
    await expect(page.getByText("Branding saved")).toBeVisible();

    // The whole dashboard takes it up: the name, the logo and the colour.
    const shell = page.locator("aside").getByTestId("brand");
    await expect(shell).toContainText(name);
    await expect(shell.locator("img")).toHaveAttribute("src", /^data:image\/png;base64,/);
    await expect.poll(() => page.evaluate(() => document.documentElement.style.getPropertyValue("--primary"))).toBe("#0a7d4f");
    await expect.poll(() => page.title()).toContain(name);

    // Before anyone signs in.
    const visitor = await browser.newPage();
    await visitor.goto("/login");
    await expect(visitor.getByTestId("brand")).toContainText(name);
    await expect(visitor.getByTestId("brand").locator("img")).toBeVisible();
    await visitor.close();

    // Taken off again.
    await card.getByRole("button", { name: "Use the default look" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Use the default" }).click();
    await expect(page.getByText("Back to the default look")).toBeVisible();
    await expect(shell).toContainText("LLMVega");
    await expect(shell.locator("img")).toHaveCount(0);
    await expect.poll(() => page.evaluate(() => document.documentElement.style.getPropertyValue("--primary"))).toBe("");
  });

  test("an organization's admin sees its teams, keys and usage, and is told so", async ({ page, request }) => {
    const mine = await admin(request, "POST", "/admin/v1/organizations", { name: unique("Mine") });
    const other = await admin(request, "POST", "/admin/v1/organizations", { name: unique("Other") });
    const myTeam = await admin(request, "POST", "/admin/v1/teams", { name: unique("my-team"), organization_id: mine.id });
    const otherTeam = await admin(request, "POST", "/admin/v1/teams", { name: unique("other-team"), organization_id: other.id });
    const myKey = await admin(request, "POST", "/admin/v1/keys", { name: unique("my-key"), team_id: myTeam.id });
    const otherKey = await admin(request, "POST", "/admin/v1/keys", { name: unique("other-key"), team_id: otherTeam.id });
    const { email } = await scopedPerson("admin", { type: "organization", id: mine.id });

    await signIn(page, email);
    await page.goto("/teams");
    await expect(page.getByTestId("scope-note")).toHaveText(`You see teams of ${mine.name} (organization).`);
    await expect(page.getByRole("link", { name: myTeam.name })).toBeVisible();
    await expect(page.getByRole("link", { name: otherTeam.name })).toHaveCount(0);

    await page.goto("/keys");
    await expect(page.getByTestId("scope-note")).toHaveText(`You see keys of ${mine.name} (organization), and your own.`);
    await expect(page.getByRole("link", { name: myKey.name })).toBeVisible();
    await expect(page.getByRole("link", { name: otherKey.name })).toHaveCount(0);

    await page.goto("/usage");
    await expect(page.getByTestId("scope-note")).toHaveText(`You see usage of ${mine.name} (organization).`);

    // The palette finds only what they may see.
    await page.keyboard.press("ControlOrMeta+k");
    await page.getByRole("combobox", { name: "Search or jump to" }).fill(otherTeam.name);
    await expect(page.getByRole("option").filter({ hasText: otherTeam.name })).toHaveCount(0);
    await page.getByRole("combobox", { name: "Search or jump to" }).fill(myTeam.name);
    await expect(page.getByRole("option").filter({ hasText: myTeam.name })).toBeVisible();
  });

  test("a developer in a team sees that team's keys and their own; someone with no role, their own", async ({ page, request }) => {
    const org = await admin(request, "POST", "/admin/v1/organizations", { name: unique("Dev org") });
    const team = await admin(request, "POST", "/admin/v1/teams", { name: unique("dev-team"), organization_id: org.id });
    const elsewhere = await admin(request, "POST", "/admin/v1/teams", { name: unique("elsewhere"), organization_id: org.id });
    const teamKey = await admin(request, "POST", "/admin/v1/keys", { name: unique("team-key"), team_id: team.id });
    const otherKey = await admin(request, "POST", "/admin/v1/keys", { name: unique("elsewhere-key"), team_id: elsewhere.id });
    const dev = await scopedPerson("developer", { type: "team", id: team.id, org: org.id });
    const ownKey = await admin(request, "POST", "/admin/v1/keys", { name: unique("own-key"), user_id: dev.uid });

    await signIn(page, dev.email);
    await page.goto("/keys");
    await expect(page.getByTestId("scope-note")).toHaveText(`You see keys of ${team.name} (team), and your own.`);
    await expect(page.getByRole("link", { name: teamKey.name })).toBeVisible();
    await expect(page.getByRole("link", { name: ownKey.name })).toBeVisible();
    await expect(page.getByRole("link", { name: otherKey.name })).toHaveCount(0);
    await expect(page.getByRole("navigation", { name: "Main" }).getByRole("link", { name: "Users" })).toHaveCount(0);

    // Without any role: only what is theirs, and screens about others are not offered.
    const loner = await scopedPerson(null);
    const lonerKey = await admin(request, "POST", "/admin/v1/keys", { name: unique("loner-key"), user_id: loner.uid });
    await page.context().clearCookies();
    await signIn(page, loner.email);
    await page.goto("/keys");
    await expect(page.getByTestId("scope-note")).toHaveText("You see your own keys.");
    await expect(page.getByRole("link", { name: lonerKey.name })).toBeVisible();
    await expect(page.getByRole("link", { name: teamKey.name })).toHaveCount(0);
    const nav = page.getByRole("navigation", { name: "Main" });
    for (const hidden of ["Usage", "Teams", "Request log", "Budgets"]) await expect(nav.getByRole("link", { name: hidden, exact: true })).toHaveCount(0);
  });
});
