import { expect, test } from "@playwright/test";
import { admin, mail, MASTER, MOCK, person, signIn } from "./support";

const unique = (what: string) => `${what}-${Date.now().toString(36)}`;

test.describe("logging, alerts and settings", () => {
  let email: string;
  test.beforeAll(async ({ request }) => {
    email = await person(request);
  });
  test.beforeEach(async ({ page }) => signIn(page, email));

  test("log destinations are added, tested, changed with their secrets typed again, and keys left out", async ({ page, request }) => {
    const hook = unique("hook");
    const down = unique("down");
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("logged") });

    await page.goto("/log-destinations");
    await page.getByRole("button", { name: "Add a destination" }).first().click();
    let dialog = page.getByRole("dialog");
    await dialog.getByRole("button", { name: "Add destination" }).click();
    await expect(dialog.getByText("1 to 64 letters, digits, - or _.")).toBeVisible();
    await dialog.getByLabel("Name").fill(hook);
    await dialog.getByLabel("URL").fill(`${MOCK}/echo/hook/t0ken`);
    await dialog.getByRole("button", { name: "Add a header" }).click();
    await dialog.getByLabel("Header 1 name").fill("authorization");
    await dialog.getByLabel("Header 1 value").fill("Bearer secret-value");
    await dialog.getByLabel("Leave out who asked").check();
    await dialog.getByRole("button", { name: "Add destination" }).click();
    await expect(dialog).toBeHidden();
    const row = page.getByTestId(`destination-${hook}`);
    await expect(row).toContainText("Every request");
    // The path and the header's value are never shown.
    await expect(row).toContainText("(path hidden)");
    await expect(page.getByText("secret-value")).toHaveCount(0);

    await row.getByRole("button", { name: `Test ${hook}` }).click();
    await expect(page.getByTestId(`test-${hook}`)).toContainText("Delivered");

    // Saving replaces it whole, so what was hidden is asked for again.
    await row.getByRole("button", { name: `Edit ${hook}` }).click();
    dialog = page.getByRole("dialog");
    await expect(dialog.getByLabel("Header 1 name")).toHaveValue("authorization");
    await expect(dialog.getByLabel("Leave out who asked")).toBeChecked();
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog.getByText("Type the URL again: it is never shown, and saving replaces it.")).toBeVisible();
    await expect(dialog.getByText("Type each header's value again: they are never shown.")).toBeVisible();
    await dialog.getByLabel("URL").fill(`${MOCK}/echo/hook/n3w`);
    await dialog.getByLabel("Header 1 value").fill("Bearer another");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog).toBeHidden();
    const listed = (await admin(request, "GET", "/admin/v1/log_destinations")).data.find((d: { name: string }) => d.name === hook);
    expect(listed.settings.redact_identities).toBe(true);
    expect(listed.settings.webhook.headers).toEqual({ authorization: "(hidden)" });

    // One that refuses everything says why.
    await page.getByRole("button", { name: "Add a destination" }).first().click();
    dialog = page.getByRole("dialog");
    await dialog.getByLabel("Name").fill(down);
    await dialog.getByLabel("URL").fill(`${MOCK}/echo/status-503`);
    await dialog.getByRole("button", { name: "Add destination" }).click();
    await expect(dialog).toBeHidden();
    await page.getByTestId(`destination-${down}`).getByRole("button", { name: `Test ${down}` }).click();
    await expect(page.getByTestId(`test-${down}`)).toContainText("Not delivered");

    // Where one key's requests go, and a test of each.
    const reach = page.locator("#key-reach");
    await reach.getByLabel("Key").click();
    await page.getByRole("option", { name: key.name }).click();
    const reached = reach.getByRole("list", { name: "Destinations this key reaches" });
    await expect(reached).toContainText(hook);
    await expect(reached).toContainText(down);
    await reach.getByRole("button", { name: "Test them" }).click();
    await expect(reached.getByRole("listitem").filter({ hasText: hook })).toContainText("Delivered");
    await expect(reached.getByRole("listitem").filter({ hasText: down })).toContainText("Not delivered");

    // Left out of every export, then exported again.
    const leftOut = page.locator("#left-out");
    await leftOut.getByLabel("Key").click();
    await page.getByRole("option", { name: key.name }).click();
    await leftOut.getByRole("button", { name: "Leave out" }).click();
    await expect(leftOut.getByRole("list", { name: "Left out of exports" })).toContainText(`Key ${key.name}`);
    await expect(reach).toContainText("left out of every export");
    expect((await admin(request, "GET", "/admin/v1/log_exclusions")).keys).toContain(key.id);
    await leftOut.getByRole("listitem").filter({ hasText: key.name }).getByRole("button", { name: "Export again" }).click();
    await expect(reached).toContainText(hook);

    for (const name of [hook, down]) {
      await page.getByTestId(`destination-${name}`).getByRole("button", { name: `Remove ${name}` }).click();
      await page.getByRole("alertdialog").getByRole("button", { name: "Remove" }).click();
      await expect(page.getByTestId(`destination-${name}`)).toHaveCount(0);
    }
  });

  test("an alert rule is added, tried by email and webhook, changed and removed", async ({ page, request }) => {
    const name = unique("oncall");
    const to = `${name}@e2e.test`;
    await page.goto("/alerts");
    await page.getByRole("button", { name: "Add a rule" }).first().click();
    const dialog = page.getByRole("dialog");
    await dialog.getByRole("button", { name: "Add rule" }).click();
    await expect(dialog.getByText("At least one address, or a webhook.")).toBeVisible();
    await dialog.getByLabel("Name").fill(name);
    await dialog.getByLabel("Email").fill(to);
    await dialog.getByLabel("Email").press("Enter");
    await dialog.getByRole("button", { name: "Add a webhook" }).click();
    await dialog.getByLabel("Webhook 1 address").fill(`${MOCK}/echo/alert/s3cret`);
    await dialog.getByLabel("Log destination failing").check();
    await dialog.getByLabel("Send again after (minutes)").fill("30");
    await dialog.getByRole("button", { name: "Add rule" }).click();
    await expect(dialog).toBeHidden();
    const row = page.getByTestId(`rule-${name}`);
    await expect(row).toContainText("Log destination failing");
    await expect(row).toContainText(to);
    await expect(row).toContainText("Slack webhook (127.0.0.1)");
    await expect(row).not.toContainText("s3cret");
    await expect(row).toContainText("every 30 minutes");

    await row.getByRole("button", { name: `Send a test for ${name}` }).click();
    await expect(page.getByTestId(`rule-test-${name}`)).toHaveText(`Test sent to the webhook at 127.0.0.1, ${to}.`);
    await expect(async () => {
      const sent = (await mail(request)).filter((m) => m.to.includes(to));
      expect(sent).toHaveLength(1);
      expect(sent[0]!.subject).toBe("[LLMVega] Test alert");
      expect(sent[0]!.body).toContain(name);
    }).toPass({ timeout: 10_000 });

    await row.getByRole("button", { name: `Edit ${name}` }).click();
    await expect(dialog.getByTestId("kept-webhooks")).toContainText("Keeps its webhook: Slack (127.0.0.1)");
    await dialog.getByLabel("Send again after (minutes)").fill("0");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog.getByText("Whole minutes, from 1 to 10080 (a week).")).toBeVisible();
    await dialog.getByLabel("Send again after (minutes)").fill("120");
    await dialog.getByLabel("Budget used up").check();
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog).toBeHidden();
    await expect(row).toContainText("every 2 hours");
    const saved = (await admin(request, "GET", "/admin/v1/alert_rules")).data.find((r: { name: string }) => r.name === name);
    expect(saved).toMatchObject({ kinds: ["budget_exhausted", "export_failing"], repeat_after_mins: 120, source: "api", webhooks: [{ format: "slack", host: "127.0.0.1" }] });
    expect(JSON.stringify(saved)).not.toContain("s3cret");

    await expect(page.getByRole("table", { name: "Alerts sent" }).or(page.getByText("Nothing was sent in this time."))).toBeVisible();
    await row.getByRole("button", { name: `Remove ${name}` }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Remove" }).click();
    await expect(row).toHaveCount(0);
  });

  test("a provider's discount and margin are set, changed and taken back in settings", async ({ page, request }) => {
    // A provider no other test sends requests to, so nothing else is charged differently.
    await page.goto("/settings");
    const card = page.locator("#discounts");
    await card.getByRole("button", { name: "Set a discount or margin" }).click();
    let dialog = page.getByRole("dialog", { name: "Set a discount or margin" });
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog.getByRole("alert")).toHaveText("Choose a provider.");
    await dialog.getByLabel("Provider").click();
    await page.getByRole("option", { name: "anthropic", exact: true }).click();
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog.getByRole("alert")).toHaveText("Give a discount, a margin, or both.");
    await dialog.getByLabel("Discount (%)").fill("150");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog.getByRole("alert")).toHaveText("A discount is at most 100%.");
    await dialog.getByLabel("Discount (%)").fill("12.5");
    await dialog.getByLabel("Margin (%)").fill("20");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog).toBeHidden();

    const row = card.getByTestId("adjustment-anthropic");
    await expect(row).toContainText("12.5%");
    await expect(row).toContainText("20%");
    await expect(row).toContainText("Set here");
    const saved = await admin(request, "GET", "/admin/v1/pricing/adjustments");
    const mine = saved.data.find((a: { provider: string }) => a.provider === "anthropic");
    expect([Number(mine.discount), Number(mine.margin)]).toEqual([0.125, 0.2]);

    // Changed: the margin left out, only the discount stays.
    await row.getByRole("button", { name: "Change" }).click();
    dialog = page.getByRole("dialog", { name: "Discount and margin for anthropic" });
    await expect(dialog.getByLabel("Discount (%)")).toHaveValue("12.5");
    await dialog.getByLabel("Margin (%)").fill("");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog).toBeHidden();
    await expect(row.getByRole("cell").nth(2)).toHaveText("—");

    await row.getByRole("button", { name: "Remove what was set here for anthropic" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Remove", exact: true }).click();
    await expect(row).toHaveCount(0);
  });

  test("sign-on providers, group bindings, token mappings, mail and the configuration in effect", async ({ page, request }) => {
    const id = unique("okta");
    const group = unique("eng");
    const subject = unique("svc");
    const team = await admin(request, "POST", "/admin/v1/teams", { name: unique("bound") });
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("mapped") });
    await page.goto("/settings");

    // A provider, with its callback address following its id.
    await page.getByRole("button", { name: "Add a provider" }).click();
    let dialog = page.getByRole("dialog");
    await dialog.getByLabel("Id", { exact: true }).fill(id);
    await expect(dialog.getByLabel("Callback address")).toHaveValue(new RegExp(`/auth/sso/${id}/callback$`));
    await dialog.getByLabel("Issuer").fill("http://idp.e2e.test");
    await dialog.getByLabel("Client id").fill("dashboard");
    await dialog.getByLabel("Client secret").fill("client-secret-value");
    await dialog.getByRole("button", { name: "Add provider" }).click();
    await expect(dialog.getByText("An https URL (plain http only to this machine).")).toBeVisible();
    await dialog.getByLabel("Issuer").fill("https://idp.e2e.test");
    await dialog.getByLabel("Make an account on first sign-in").check();
    await dialog.getByRole("button", { name: "Add provider" }).click();
    await expect(dialog).toBeHidden();
    await expect(page.getByTestId(`sso-${id}`)).toContainText(`/auth/sso/${id}/start`);
    // Edited without its secret, which is kept.
    await page.getByTestId(`sso-${id}`).getByRole("button", { name: `Edit ${id}` }).click();
    dialog = page.getByRole("dialog");
    await expect(dialog.getByLabel("Id", { exact: true })).toBeDisabled();
    await expect(dialog.getByLabel("Make an account on first sign-in")).toBeChecked();
    await dialog.getByLabel("Client id").fill("dashboard-2");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(dialog).toBeHidden();
    const provider = await admin(request, "GET", `/admin/v1/sso_providers/${id}`);
    expect(provider).toMatchObject({ client_id: "dashboard-2", identity: { auto_provision: true } });
    expect(JSON.stringify(provider)).not.toContain("client-secret-value");

    // Members of a group belong to a team.
    await page.getByRole("button", { name: "Add a binding" }).click();
    dialog = page.getByRole("dialog");
    await dialog.getByLabel("Group", { exact: true }).fill(group);
    await dialog.getByRole("button", { name: "Bind" }).click();
    await expect(dialog.getByText("Give a role, team membership, or both.")).toBeVisible();
    await dialog.getByLabel("Team", { exact: true }).click();
    await page.getByRole("option", { name: team.name }).click();
    await dialog.getByLabel("Members of the group belong to the team").check();
    await dialog.getByRole("button", { name: "Bind" }).click();
    await expect(dialog).toBeHidden();
    await expect(page.getByTestId(`binding-${group}`)).toContainText(`membership of Team ${team.name}`);

    // A token's subject acts as a key.
    await page.getByRole("button", { name: "Map a subject" }).click();
    dialog = page.getByRole("dialog");
    await dialog.getByLabel("Subject").fill(subject);
    await dialog.getByLabel("Key", { exact: true }).click();
    await page.getByRole("option", { name: key.name }).click();
    await dialog.getByRole("button", { name: "Map" }).click();
    await expect(dialog).toBeHidden();
    await expect(page.getByTestId(`mapping-${subject}`)).toContainText(key.name);

    // A test message.
    const to = `${unique("ops")}@e2e.test`;
    await page.getByLabel("Send a test message to").fill(to);
    await page.getByRole("button", { name: "Send a test" }).click();
    await expect(page.getByTestId("mail-outcome")).toContainText(`Sent to ${to}`);
    expect((await mail(request)).filter((m) => m.to.includes(to)).map((m) => m.subject)).toEqual(["[LLMVega] Test message"]);

    // The file as written, with no secret in it, and what was added while running.
    const file = page.getByLabel("The configuration file");
    await expect(file).toContainText("master_key: (hidden)");
    await expect(file).toContainText("issuer: https://idp.e2e.test");
    await expect(file).not.toContainText(MASTER);
    await expect(page.getByRole("list", { name: "Changed while running" })).toContainText("Single sign-on providers");

    await page.getByTestId(`sso-${id}`).getByRole("button", { name: `Remove ${id}` }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Remove" }).click();
    await expect(page.getByTestId(`sso-${id}`)).toHaveCount(0);
  });
});
