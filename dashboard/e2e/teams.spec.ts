import { expect, test } from "@playwright/test";
import { admin, chat, freshEmail, person, signIn } from "./support";

const MOCK = process.env.E2E_MOCK_URL ?? "http://127.0.0.1:19998/v1";

test.describe("teams", () => {
  let email: string;
  test.beforeAll(async ({ request }) => {
    email = await person(request);
  });
  test.beforeEach(async ({ page }) => signIn(page, email));

  test("a team is created, staffed, given models and keys, and deleted once empty", async ({ page, request }) => {
    const name = `Team ${Date.now().toString(36)}`;
    // Someone to add, with an account already.
    const member = await person(request, "viewer");

    await page.goto("/teams");
    await page.getByRole("button", { name: "Create a team" }).first().click();
    const dialog = page.getByRole("dialog", { name: "Create a team" });
    await dialog.getByLabel("Name").fill(name);
    await dialog.getByLabel("Models").fill("gpt-4o");
    await dialog.getByLabel("Models").press("Enter");
    await dialog.getByRole("button", { name: "Create the team" }).click();
    await expect(page.getByRole("heading", { name })).toBeVisible();
    const teamId = page.url().split("/").pop()!;

    // Members, with a role in this team.
    await page.getByRole("button", { name: "Add people" }).click();
    const add = page.getByRole("dialog", { name: `Add people to ${name}` });
    await add.getByLabel("Find people by name or email").fill(member);
    await add.getByRole("button", { name: "Find" }).click();
    await add.getByRole("listitem").filter({ hasText: member }).getByRole("button", { name: "Add" }).click();
    await expect(add).toBeHidden();
    const memberRow = page.getByRole("row").filter({ hasText: member });
    await expect(memberRow).toBeVisible();
    await expect(memberRow.getByLabel(`Role of ${member}`)).toContainText("Developer");
    await memberRow.getByLabel(`Role of ${member}`).click();
    await page.getByRole("option", { name: "Viewer", exact: true }).click();
    await expect(memberRow.getByLabel(`Role of ${member}`)).toContainText("Viewer");
    const bindings = await admin(request, "GET", `/admin/v1/role_bindings?scope_type=team&scope_id=${teamId}`);
    expect(bindings.data.map((b: { role_id: string }) => b.role_id)).toEqual(["viewer"]);

    // Its settings: models it may use, including the one it is about to bring.
    for (const m of ["claude-sonnet", "team-private"]) {
      await page.getByLabel("Models").first().fill(m);
      await page.getByLabel("Models").first().press("Enter");
    }
    await page.getByRole("button", { name: "Save", exact: true }).click();
    await expect(page.getByText("Saved")).toBeVisible();
    const team = await admin(request, "GET", `/admin/v1/teams/${teamId}`);
    expect(team.models).toEqual(["gpt-4o", "claude-sonnet", "team-private"]);

    // Its own model, reachable through its keys.
    await page.getByRole("button", { name: "Add a model" }).click();
    const tm = page.getByRole("dialog", { name: `Add a model for ${name}` });
    await tm.getByLabel("Name").fill("team-private");
    await tm.getByLabel("The provider's model").fill("mock-private");
    await tm.getByLabel("Address").fill(MOCK);
    await tm.getByLabel("API key").fill("mock-key");
    await tm.getByRole("button", { name: "Add the model" }).click();
    await expect(tm).toBeHidden();
    await expect(page.getByRole("cell", { name: "team-private", exact: true })).toBeVisible();
    const key = await admin(request, "POST", "/admin/v1/keys", { team_id: teamId, name: freshEmail("tk").split("@")[0] });
    expect((await chat(request, key.key, "team-private")).status()).toBe(200);
    await page.reload();
    await expect(page.getByRole("link", { name: key.name })).toBeVisible();

    // Blocked, its keys stop; it cannot be deleted while it has them.
    await page.getByRole("button", { name: "Block", exact: true }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Block", exact: true }).click();
    await expect(page.getByRole("heading", { name }).getByText("Blocked")).toBeVisible();
    expect((await chat(request, key.key, "gpt-4o")).status()).not.toBe(200);
    await page.getByRole("button", { name: "Delete", exact: true }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete", exact: true }).click();
    await expect(page.getByText(/still has 1 key/)).toBeVisible();
    await page.getByRole("alertdialog").getByRole("button", { name: "Cancel" }).click();

    // Emptied, it goes.
    await admin(request, "DELETE", `/admin/v1/keys/${key.id}`);
    await page.getByRole("row").filter({ hasText: member }).getByRole("button", { name: `Remove ${member}` }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Remove", exact: true }).click();
    await expect(page.getByRole("row").filter({ hasText: member })).toHaveCount(0);
    await page.getByRole("button", { name: "Delete", exact: true }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete", exact: true }).click();
    await expect(page).toHaveURL(/\/teams$/);
    await expect(page.getByRole("link", { name })).toHaveCount(0);
  });
});
