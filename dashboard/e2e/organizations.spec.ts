import { expect, test } from "@playwright/test";
import { admin, person, signIn } from "./support";

test.describe("organizations", () => {
  let email: string;
  test.beforeAll(async ({ request }) => {
    email = await person(request);
  });
  test.beforeEach(async ({ page }) => signIn(page, email));

  test("an organization is created, staffed, limited, and deleted once empty", async ({ page, request }) => {
    const name = `Org ${Date.now().toString(36)}`;
    const member = await person(request, "viewer");

    await page.goto("/organizations");
    await page.getByRole("button", { name: "Create an organization" }).first().click();
    const dialog = page.getByRole("dialog", { name: "Create an organization" });
    await dialog.getByLabel("Name").fill(name);
    await dialog.getByLabel("Models").fill("gpt-4o");
    await dialog.getByLabel("Models").press("Enter");
    await dialog.getByRole("button", { name: "Create the organization" }).click();
    await expect(page.getByRole("heading", { name })).toBeVisible();
    const orgId = page.url().split("/").pop()!;

    // Its models, widened by an instance owner.
    await page.getByLabel("Models").fill("claude-sonnet");
    await page.getByLabel("Models").press("Enter");
    await page.getByRole("button", { name: "Save", exact: true }).click();
    await expect(page.getByText("Saved")).toBeVisible();
    expect((await admin(request, "GET", `/admin/v1/organizations/${orgId}`)).models).toEqual(["gpt-4o", "claude-sonnet"]);

    // A member with a role in it, which the person's own page then shows.
    await page.getByRole("button", { name: "Add people" }).click();
    const add = page.getByRole("dialog", { name: `Add people to ${name}` });
    await add.getByLabel("Find people by name or email").fill(member);
    await add.getByRole("button", { name: "Find" }).click();
    await add.getByRole("listitem").filter({ hasText: member }).getByRole("button", { name: "Add" }).click();
    await expect(add).toBeHidden();
    const row = page.getByRole("row").filter({ hasText: member });
    await expect(row.getByLabel(`Role of ${member}`)).toContainText("Viewer");
    const bindings = await admin(request, "GET", `/admin/v1/role_bindings?scope_type=organization&scope_id=${orgId}`);
    expect(bindings.data.map((b: { role_id: string }) => b.role_id)).toEqual(["viewer"]);
    await row.getByRole("link", { name: member }).click();
    await expect(page.getByRole("heading", { name: member })).toBeVisible();
    await expect(page.getByRole("link", { name, exact: true }).first()).toBeVisible();
    await expect(page.getByRole("row").filter({ hasText: "Viewer" }).getByRole("link", { name })).toBeVisible();
    await page.goBack();

    // Its teams are listed; while it has one, it stays.
    const team = await admin(request, "POST", "/admin/v1/teams", { name: `${name} team`, organization_id: orgId });
    await page.reload();
    await expect(page.getByRole("link", { name: `${name} team` })).toBeVisible();
    await page.getByRole("button", { name: "Delete", exact: true }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete", exact: true }).click();
    await expect(page.getByText(/still has 1 team/)).toBeVisible();
    await page.getByRole("alertdialog").getByRole("button", { name: "Cancel" }).click();

    // Blocked, then emptied and gone.
    await page.getByRole("button", { name: "Block", exact: true }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Block", exact: true }).click();
    await expect(page.getByRole("heading", { name }).getByText("Blocked")).toBeVisible();
    await admin(request, "DELETE", `/admin/v1/teams/${team.id}`);
    await page.getByRole("button", { name: "Delete", exact: true }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete", exact: true }).click();
    await expect(page).toHaveURL(/\/organizations$/);
    await expect(page.getByRole("link", { name })).toHaveCount(0);
  });

  test("an organization's own admin may rename it but not widen its models", async ({ page, request }) => {
    const org = await admin(request, "POST", "/admin/v1/organizations", { name: `Limited ${Date.now().toString(36)}`, models: ["gpt-4o"] });
    const orgAdmin = await person(request, "viewer");
    const users = await admin(request, "GET", `/admin/v1/users?q=${encodeURIComponent(orgAdmin)}`);
    const uid = users.data[0].id;
    // Only an organization role: their instance one goes.
    const theirs = await admin(request, "GET", `/admin/v1/role_bindings?user_id=${uid}`);
    for (const b of theirs.data) await admin(request, "DELETE", `/admin/v1/role_bindings/${b.id}`);
    await admin(request, "POST", `/admin/v1/organizations/${org.id}/members`, { user_id: uid });
    await admin(request, "POST", "/admin/v1/role_bindings", { user_id: uid, role: "admin", scope_type: "organization", scope_id: org.id });

    await page.context().clearCookies();
    await signIn(page, orgAdmin);
    await page.goto("/organizations");
    await expect(page.getByRole("button", { name: "Create an organization" })).toHaveCount(0);
    await page.getByRole("link", { name: org.name }).click();
    await expect(page.getByText("set by the instance's administrators")).toBeVisible();
    await expect(page.getByRole("button", { name: "Delete", exact: true })).toHaveCount(0);
    await page.getByLabel("Name").fill(`${org.name} renamed`);
    await page.getByRole("button", { name: "Save", exact: true }).click();
    await expect(page.getByRole("heading", { name: `${org.name} renamed` })).toBeVisible();
  });
});
