import { expect, test, type APIRequestContext } from "@playwright/test";
import { admin, GATEWAY, person, signIn } from "./support";

const unique = (what: string) => `${what}-${Date.now().toString(36)}`;

function say(request: APIRequestContext, key: string, text: string) {
  return request.post(`${GATEWAY}/v1/chat/completions`, {
    headers: { authorization: `Bearer ${key}` },
    data: { model: "gpt-4o", messages: [{ role: "user", content: text }] },
  });
}

test.describe("guardrails and policies", () => {
  let email: string;
  test.beforeAll(async ({ request }) => {
    email = await person(request);
  });
  test.beforeEach(async ({ page }) => signIn(page, email));

  test("a built-in guardrail is added, tried, attached to a key, and its checks are counted", async ({ page, request }) => {
    const name = unique("words");
    const word = unique("plum");
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("guarded") });

    await page.goto("/guardrails");
    await page.getByRole("link", { name: "Add a guardrail" }).first().click();
    await page.getByLabel("Name").fill(name);
    // Words only, blocked.
    await page.getByLabel("Personal data").uncheck();
    await page.getByLabel("Words", { exact: true }).check();
    await page.getByLabel("Words or phrases").fill(word);
    await page.getByLabel("Words or phrases").press("Enter");
    await page.getByRole("button", { name: "Add the guardrail" }).click();
    await expect(page.getByRole("heading", { name })).toBeVisible();
    await expect(page.getByText("Built in: 1 word, block")).toBeVisible();

    // Tried without calling a model.
    await page.getByLabel("Text").fill(`a ${word} please`);
    await page.getByRole("button", { name: "Check this text" }).click();
    await expect(page.getByTestId("test-result")).toContainText("Blocked");
    await page.getByLabel("Text").fill("an apple please");
    await page.getByRole("button", { name: "Check this text" }).click();
    await expect(page.getByTestId("test-result")).toContainText("Let through.");

    // Not attached yet: the key's requests go through.
    expect((await say(request, key.key, `a ${word}`)).status()).toBe(200);
    await page.getByRole("button", { name: "Attach" }).click();
    const dialog = page.getByRole("dialog");
    await dialog.getByLabel("Attach to").click();
    await page.getByRole("option", { name: "Key" }).click();
    await dialog.getByLabel("Key").click();
    await page.getByRole("option", { name: key.name }).click();
    await dialog.getByRole("button", { name: "Attach" }).click();
    await expect(page.getByRole("table", { name: "Attached to" })).toContainText(`Key ${key.name}`);
    expect((await say(request, key.key, `a ${word}`)).status()).toBe(400);
    expect((await say(request, key.key, "an apple")).status()).toBe(200);

    // Counted on the list.
    await page.getByRole("link", { name: "Guardrails" }).first().click();
    await expect(page.getByTestId(`guardrail-${name}`)).toContainText("Where attached");
    const report = page.getByTestId(`report-${name}`);
    await expect(async () => {
      await page.reload();
      await expect(report).toBeVisible({ timeout: 1000 });
    }).toPass({ timeout: 15_000 });
    await expect(report.getByRole("cell").nth(1)).toHaveText("2");
    await expect(report.getByRole("cell").nth(3)).toHaveText("1");
  });

  test("a team's and a key's own pages show their guardrails, attached and detached from there", async ({ page, request }) => {
    const name = unique("team-words");
    const word = unique("fig");
    await admin(request, "POST", "/admin/v1/guardrails", { name, kind: "builtin", builtin: { keywords: { words: [word], action: "block" } } });
    const team = await admin(request, "POST", "/admin/v1/teams", { name: unique("guarded-team") });
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("guarded-key"), team_id: team.id });

    await page.goto(`/teams/${team.id}`);
    await expect(page.getByText("None attached to this team.")).toBeVisible();
    await page.getByLabel("Attach a guardrail").click();
    await page.getByRole("option", { name, exact: true }).click();
    await page.getByRole("button", { name: "Attach", exact: true }).click();
    const row = page.getByTestId(`guardrail-here-${name}`);
    await expect(row).toContainText("1 word, block");
    // It holds for the team's keys.
    expect((await say(request, key.key, `a ${word} for you`)).status()).toBe(400);

    // Not attached to the key itself, which names it on the team's page instead.
    await page.goto(`/keys/${key.id}`);
    await expect(page.getByText("None attached to this key.")).toBeVisible();
    await page.goto(`/teams/${team.id}`);
    await row.getByRole("link", { name }).click();
    await expect(page).toHaveURL(/\/guardrails\//);
    await page.goBack();
    await page.getByRole("button", { name: `Detach ${name}` }).click();
    await page.getByRole("button", { name: "Detach", exact: true }).click();
    await expect(page.getByText("None attached to this team.")).toBeVisible();
    await expect(async () => expect((await say(request, key.key, `a ${word} for you`)).status()).toBe(200)).toPass({ timeout: 10_000 });
  });

  test("a policy is made, attached, explained, given a new version, compared and rolled back", async ({ page, request }) => {
    const pii = unique("pii");
    const words = unique("words");
    const word = unique("fig");
    await admin(request, "POST", "/admin/v1/guardrails", { name: pii, kind: "builtin", builtin: { pii: { action: "mask" } } });
    await admin(request, "POST", "/admin/v1/guardrails", { name: words, kind: "builtin", builtin: { keywords: { words: [word], action: "block" } } });
    const team = await admin(request, "POST", "/admin/v1/teams", { name: unique("policed") });
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("policed"), team_id: team.id });
    const policy = unique("chat-safety");

    await page.goto("/policies");
    await page.getByRole("button", { name: "New policy" }).first().click();
    const dialog = page.getByRole("dialog");
    await dialog.getByLabel("Name").fill(policy);
    await dialog.getByLabel("Guardrails").fill(words);
    await dialog.getByLabel("Guardrails").press("Enter");
    await dialog.getByLabel("For these models").fill("gpt-*");
    await dialog.getByLabel("For these models").press("Enter");
    await dialog.getByRole("button", { name: "Make the policy" }).click();
    await expect(page.getByRole("heading", { name: policy })).toBeVisible();
    await expect(page.getByText("Version 1 live")).toBeVisible();
    await expect(page.getByTestId("applies")).toHaveText(words);

    // Attached to the team: its requests for gpt models meet the guardrail.
    await page.getByRole("button", { name: "Attach" }).click();
    const attach = page.getByRole("dialog");
    await attach.getByLabel("Team").click();
    await page.getByRole("option", { name: team.name }).click();
    await attach.getByRole("button", { name: "Attach" }).click();
    await expect(page.getByRole("table", { name: "Attached to" })).toContainText(`Team ${team.name}`);
    expect((await say(request, key.key, `one ${word}`)).status()).toBe(400);

    // Why, from the policies page.
    await page.getByRole("link", { name: "Policies" }).first().click();
    await expect(page.getByTestId(`policy-${policy}`)).toContainText("Requests for gpt-*");
    await page.getByLabel("Through the key").click();
    await page.getByRole("option", { name: key.name }).click();
    await page.getByLabel("For the model").fill("gpt-4o");
    await page.getByLabel("A user's message to try").fill(`a ${word} for lunch`);
    await page.getByRole("button", { name: "Work it out" }).click();
    await expect(page.getByTestId(`applies-${words}`)).toContainText(`Policy ${policy} (version 1), attached to the team ${team.name}`);
    await expect(page.getByTestId("trial")).toContainText("The text would be stopped.");

    // A second version adds personal data and leaves the word out; compared, then rolled back.
    await page.getByTestId(`policy-${policy}`).getByRole("link", { name: policy }).click();
    await page.getByRole("button", { name: "New version" }).click();
    const version = page.getByRole("dialog");
    await version.getByRole("button", { name: `Remove ${words}` }).click();
    await version.getByLabel("Guardrails").fill(pii);
    await version.getByLabel("Guardrails").press("Enter");
    await version.getByLabel("What changed, and why").fill("personal data instead");
    await version.getByRole("button", { name: "Save the version" }).click();
    await expect(page.getByText("Version 2 live")).toBeVisible();
    await expect(page.getByTestId("differences")).toContainText(`Adds ${pii}`);
    await expect(page.getByTestId("differences")).toContainText(`No longer has ${words}`);
    expect((await say(request, key.key, `one ${word}`)).status()).toBe(200);

    await page.getByTestId("version-1").getByRole("button", { name: "Roll back to this" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Roll back" }).click();
    await expect(page.getByText("Version 1 live")).toBeVisible();
    expect((await say(request, key.key, `one ${word}`)).status()).toBe(400);

    // What it reaches: the team's requests.
    await expect(async () => {
      await page.reload();
      await expect(page.getByTestId("impact")).toContainText(/^[3-9]\d* requests from 1 key in 1 team/, { timeout: 1000 });
    }).toPass({ timeout: 15_000 });
  });

  test("a team's guardrail waits for an instance administrator, who approves it for that team only", async ({ page, request }) => {
    const name = unique("team-words");
    const word = unique("kiwi");
    const team = await admin(request, "POST", "/admin/v1/teams", { name: unique("asking") });
    const key = await admin(request, "POST", "/admin/v1/keys", { name: unique("asking"), team_id: team.id });
    const other = await admin(request, "POST", "/admin/v1/keys", { name: unique("not-asking") });
    await admin(request, "POST", "/admin/v1/guardrail_submissions", {
      team_id: team.id,
      note: "words we may not say",
      guardrail: { name, kind: "builtin", builtin: { keywords: { words: [word], action: "block" } } },
    });

    await page.goto("/guardrails");
    const row = page.getByTestId(`submission-${name}`);
    await expect(row).toContainText("Waiting");
    await expect(row).toContainText(team.name);
    await expect(row).toContainText("Built in: 1 word, block");
    expect((await say(request, key.key, `a ${word}`)).status()).toBe(200);

    await row.getByRole("button", { name: "Approve" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Approve" }).click();
    await expect(row).toContainText("Approved");
    expect((await say(request, key.key, `a ${word}`)).status()).toBe(400);
    expect((await say(request, other.key, `a ${word}`)).status()).toBe(200);

    await row.getByRole("link", { name }).click();
    await expect(page.getByRole("table", { name: "Attached to" })).toContainText(`Team ${team.name}`);
  });
});
