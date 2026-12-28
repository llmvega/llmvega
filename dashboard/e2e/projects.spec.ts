import { expect, test, type APIRequestContext } from "@playwright/test";
import { admin, chat, person, signIn } from "./support";

const unique = (what: string) => `${what}-${Date.now().toString(36)}`;

test.describe("projects and customers", () => {
  let email: string;
  test.beforeAll(async ({ request }) => {
    email = await person(request);
  });
  test.beforeEach(async ({ page }) => signIn(page, email));

  test("a project is made within a team, limited, and deleted once it has no keys", async ({ page, request }) => {
    const team = await admin(request, "POST", "/admin/v1/teams", { name: unique("Projects team"), models: ["gpt-4o", "claude-sonnet"] });
    const name = unique("project");

    await page.goto("/projects");
    await page.getByRole("button", { name: "Create a project" }).first().click();
    const dialog = page.getByRole("dialog", { name: "Create a project" });
    await dialog.getByRole("button", { name: "Create the project" }).click();
    await expect(dialog.getByText("Choose its team.")).toBeVisible();
    await dialog.getByLabel("Team").click();
    await page.getByRole("option", { name: team.name }).click();
    await dialog.getByLabel("Name").fill(name);
    await dialog.getByLabel("Description").fill("The search assistant");
    await dialog.getByLabel("Models").fill("gpt-4o");
    await dialog.getByLabel("Models").press("Enter");
    await dialog.getByRole("button", { name: "Create the project" }).click();
    await expect(dialog).toBeHidden();

    const row = page.getByTestId(`project-${name}`);
    await expect(row).toContainText(team.name);
    await expect(row).toContainText("The search assistant");
    const project = (await admin(request, "GET", `/admin/v1/projects?team_id=${team.id}`)).data[0];
    expect(project.models).toEqual(["gpt-4o"]);

    // Its keys reach only its models.
    const key = await admin(request, "POST", "/admin/v1/keys", { team_id: team.id, project_id: project.id });
    expect((await chat(request, key.key, "gpt-4o")).status()).toBe(200);
    expect((await chat(request, key.key, "claude-sonnet")).status()).not.toBe(200);

    // A model outside its team's is refused, in the gateway's words.
    await row.getByRole("button", { name: `Actions for ${name}` }).click();
    await page.getByRole("menuitem", { name: "Edit" }).click();
    const edit = page.getByRole("dialog", { name: `Edit ${name}` });
    await edit.getByLabel("Models").fill("broken");
    await edit.getByLabel("Models").press("Enter");
    await edit.getByRole("button", { name: "Save" }).click();
    await expect(page.locator("[data-sonner-toast]").filter({ hasText: "broken" })).toBeVisible();
    await edit.getByRole("button", { name: "Remove broken" }).click();
    await edit.getByLabel("Models").fill("claude-sonnet");
    await edit.getByLabel("Models").press("Enter");
    await edit.getByRole("button", { name: "Save" }).click();
    await expect(edit).toBeHidden();
    await expect(row).toContainText("gpt-4o, claude-sonnet");
    expect((await chat(request, key.key, "claude-sonnet")).status()).toBe(200);

    // Blocked, its keys stop.
    await row.getByRole("button", { name: `Actions for ${name}` }).click();
    await page.getByRole("menuitem", { name: "Block" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Block", exact: true }).click();
    await expect(row).toContainText("Blocked");
    expect((await chat(request, key.key, "gpt-4o")).status()).not.toBe(200);

    // It keeps its keys until they go.
    await row.getByRole("button", { name: `Actions for ${name}` }).click();
    await page.getByRole("menuitem", { name: "Delete" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete", exact: true }).click();
    await expect(page.getByText(/still has 1 key/)).toBeVisible();
    await page.getByRole("alertdialog").getByRole("button", { name: "Cancel" }).click();
    await admin(request, "DELETE", `/admin/v1/keys/${key.id}`);
    await row.getByRole("button", { name: `Actions for ${name}` }).click();
    await page.getByRole("menuitem", { name: "Delete" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete", exact: true }).click();
    await expect(row).toHaveCount(0);
  });

  async function forCustomer(request: APIRequestContext, key: string, model: string, customer: string) {
    const resp = await request.post(`${process.env.E2E_GATEWAY_URL ?? "http://127.0.0.1:14001"}/v1/chat/completions`, {
      headers: { authorization: `Bearer ${key}` },
      data: { model, user: customer, messages: [{ role: "user", content: "hello" }] },
    });
    return resp.status();
  }

  test("a customer's models, regions and block apply to requests that name it", async ({ page, request }) => {
    const id = unique("cust");
    const key = (await admin(request, "POST", "/admin/v1/keys", {})).key;
    expect(await forCustomer(request, key, "claude-sonnet", id)).toBe(200);

    await page.goto("/customers");
    await page.getByRole("button", { name: "Add a customer" }).first().click();
    const dialog = page.getByRole("dialog", { name: "Add a customer" });
    await dialog.getByLabel("Customer ID").fill(id);
    await dialog.getByLabel("Name").fill("Acme Corp");
    await dialog.getByLabel("Models").fill("gpt-4o");
    await dialog.getByLabel("Models").press("Enter");
    await dialog.getByLabel("Regions").fill("EU West");
    await dialog.getByLabel("Regions").press("Enter");
    await expect(dialog.getByText("Lower-case letters, digits and `-`, optionally ending in `*`.")).toBeVisible();
    await dialog.getByLabel("Regions").fill("eu-*");
    await dialog.getByLabel("Regions").press("Enter");
    await dialog.getByRole("button", { name: "Add the customer" }).click();
    await expect(dialog).toBeHidden();

    const row = page.getByTestId(`customer-${id}`);
    await expect(row).toContainText("Acme Corp");
    await expect(row).toContainText("eu-*");
    const saved = (await admin(request, "GET", "/admin/v1/customers?limit=200")).data.find((c: { external_id: string }) => c.external_id === id);
    expect([saved.models, saved.allowed_regions]).toEqual([["gpt-4o"], ["eu-*"]]);

    // Anywhere again, then its models decide.
    await row.getByRole("button", { name: `Actions for ${id}` }).click();
    await page.getByRole("menuitem", { name: "Edit" }).click();
    const edit = page.getByRole("dialog", { name: "Edit Acme Corp" });
    await expect(edit.getByLabel("Customer ID")).toBeDisabled();
    await edit.getByRole("button", { name: "Remove eu-*" }).click();
    await edit.getByRole("button", { name: "Save" }).click();
    await expect(edit).toBeHidden();
    await expect(row).toContainText("Anywhere");
    expect(await forCustomer(request, key, "gpt-4o", id)).toBe(200);
    expect(await forCustomer(request, key, "claude-sonnet", id)).not.toBe(200);

    await row.getByRole("button", { name: `Actions for ${id}` }).click();
    await page.getByRole("menuitem", { name: "Block" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Block", exact: true }).click();
    await expect(row).toContainText("Blocked");
    expect(await forCustomer(request, key, "gpt-4o", id)).not.toBe(200);

    await row.getByRole("button", { name: `Actions for ${id}` }).click();
    await page.getByRole("menuitem", { name: "Delete" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete", exact: true }).click();
    await expect(row).toHaveCount(0);
    expect(await forCustomer(request, key, "claude-sonnet", id)).toBe(200);
  });

  test("a project and a customer have pages of their own, with their keys, budgets and usage", async ({ page, request }) => {
    const team = await admin(request, "POST", "/admin/v1/teams", { name: unique("Pages team"), models: ["gpt-4o", "claude-sonnet"] });
    const project = await admin(request, "POST", "/admin/v1/projects", { team_id: team.id, name: unique("page-project"), description: "Answers support mail", models: ["gpt-4o"] });
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("project-key"), team_id: team.id, project_id: project.id });
    const budget = await admin(request, "POST", "/admin/v1/budgets", { name: unique("project budget"), max_budget: "25" });
    await admin(request, "POST", `/admin/v1/budgets/${budget.id}/assignments`, { entity_type: "project", entity_id: project.id });

    await page.goto(`/projects?team=${team.id}`);
    await page.getByRole("link", { name: project.name }).click();
    await expect(page).toHaveURL(new RegExp(`/projects/${project.id}$`));
    await expect(page.getByRole("heading", { name: project.name })).toBeVisible();
    await expect(page.getByRole("link", { name: team.name })).toHaveAttribute("href", `/teams/${team.id}`);
    await expect(page.getByTestId("project-description")).toHaveText("Answers support mail");
    await expect(page.getByTestId("project-models")).toHaveText("gpt-4o");
    await expect(page.getByRole("link", { name: key.name })).toHaveAttribute("href", `/keys/${key.id}`);
    await expect(page.getByRole("region", { name: "Budgets" })).toContainText(budget.name);
    const related = page.getByRole("navigation", { name: "Related" });
    await expect(related.getByRole("link", { name: "Its usage" })).toHaveAttribute("href", `/usage?project=${project.id}`);
    await expect(related.getByRole("link", { name: "Its requests" })).toHaveAttribute("href", `/logs?project_id=${project.id}`);

    // Edited from its own page, and the gateway follows.
    await page.getByRole("button", { name: "Edit", exact: true }).click();
    const edit = page.getByRole("dialog", { name: `Edit ${project.name}` });
    await edit.getByLabel("Models").fill("claude-sonnet");
    await edit.getByLabel("Models").press("Enter");
    await edit.getByRole("button", { name: "Save" }).click();
    await expect(edit).toBeHidden();
    await expect(page.getByTestId("project-models")).toHaveText("gpt-4o, claude-sonnet");
    expect((await chat(request, key.key, "claude-sonnet")).status()).toBe(200);

    const id = unique("page-cust");
    const customer = await admin(request, "POST", "/admin/v1/customers", { external_id: id, name: "Globex", models: ["gpt-4o"] });
    await page.goto("/customers");
    await page.getByRole("link", { name: new RegExp(id) }).click();
    await expect(page).toHaveURL(new RegExp(`/customers/${customer.id}$`));
    await expect(page.getByRole("heading", { name: "Globex" })).toBeVisible();
    await expect(page.getByTestId("customer-models")).toHaveText("gpt-4o");
    await expect(page.getByTestId("customer-regions")).toHaveText("Anywhere");
    await expect(page.getByRole("navigation", { name: "Related" }).getByRole("link", { name: "Its usage" })).toHaveAttribute("href", `/usage?customer=${id}`);

    await page.getByRole("button", { name: "Block", exact: true }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Block", exact: true }).click();
    await expect(page.getByRole("heading", { name: "Globex" })).toContainText("Blocked");
    expect(await forCustomer(request, key.key, "gpt-4o", id)).not.toBe(200);

    await page.getByRole("button", { name: "Delete", exact: true }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete", exact: true }).click();
    await expect(page).toHaveURL(/\/customers$/);
  });

  test("a customer's requests are erased from its page, and the erasure is on the audit log", async ({ page, request }) => {
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("erasing") });
    const id = unique("erase-cust");
    const customer = await admin(request, "POST", "/admin/v1/customers", { external_id: id, name: "Initech" });
    expect(await forCustomer(request, key.key, "gpt-4o", id)).toBe(200);
    expect(await forCustomer(request, key.key, "gpt-4o", id)).toBe(200);
    const theirs = async () => (await admin(request, "GET", `/admin/v1/requests?end_user=${id}`)).data.length;
    await expect.poll(theirs, { timeout: 10_000 }).toBe(2);

    await page.goto(`/customers/${customer.id}`);
    await page.getByRole("button", { name: "Erase their requests" }).click();
    const ask = page.getByRole("alertdialog", { name: "Erase Initech's requests?" });
    await expect(ask).toContainText("cannot be undone");
    await ask.getByRole("button", { name: "Erase", exact: true }).click();
    await expect(page.getByText(/Erased 2 requests/)).toBeVisible();
    expect(await theirs()).toBe(0);
    const audit = await admin(request, "GET", "/admin/v1/audit?action=requests.erase");
    expect(audit.data.some((e: { object_id: string }) => e.object_id === `end_user:${id}`)).toBe(true);
  });
});
