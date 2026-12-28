import { expect, test } from "@playwright/test";
import { admin, freshEmail, GATEWAY, mail, PASSWORD, person, signIn } from "./support";


test.describe("users", () => {
  let email: string;
  test.beforeAll(async ({ request }) => {
    email = await person(request);
  });
  test.beforeEach(async ({ page }) => signIn(page, email));

  test("someone invited here follows the link, and can be found, given roles and reset", async ({ page, browser, request }) => {
    const invitee = freshEmail("invitee");
    const team = await admin(request, "POST", "/admin/v1/teams", { name: `Invited into ${Date.now().toString(36)}` });

    await page.goto("/users");
    await page.getByRole("button", { name: "Invite someone" }).click();
    const dialog = page.getByRole("dialog", { name: "Invite someone" });
    await dialog.getByLabel("Email", { exact: true }).fill("not an address");
    await dialog.getByRole("button", { name: "Invite them" }).click();
    await expect(dialog.getByText("An email address, such as ada@example.com.")).toBeVisible();
    await dialog.getByLabel("Email", { exact: true }).fill(invitee);
    await dialog.getByLabel("Team").click();
    await page.getByRole("option", { name: team.name }).click();
    await dialog.getByLabel("Role").click();
    await page.getByRole("option", { name: "Developer", exact: true }).click();
    await dialog.getByLabel("Valid for (days)").fill("2");
    await dialog.getByRole("button", { name: "Invite them" }).click();

    // This gateway sends mail, so the link goes to them and is not shown here.
    await expect(page.getByText(`Invitation emailed to ${invitee}`)).toBeVisible();
    await expect(page.getByRole("dialog", { name: "Their invitation link" })).toHaveCount(0);
    const sent = (await mail(request)).filter((m) => m.to.includes(invitee));
    expect(sent).toHaveLength(1);
    expect(sent[0]!.subject).toBe("You have been invited");
    const token = sent[0]!.body.match(/accept-invitation\?token=(\S+)/)?.[1];
    expect(token).toBeTruthy();
    const link = `/accept-invitation?token=${encodeURIComponent(token!)}`;
    const invitation = page.getByTestId("invitations").getByRole("row").filter({ hasText: invitee });
    await expect(invitation).toContainText("Pending");
    await expect(invitation).toContainText(`Team ${team.name}`);

    // They accept it in their own browser.
    const theirs = await browser.newPage();
    await theirs.goto(new URL(link, page.url()).href);
    await expect(theirs.getByText(invitee)).toBeVisible();
    await theirs.getByLabel("Choose a password").fill(PASSWORD);
    await theirs.getByLabel("Confirm the password").fill(PASSWORD);
    await theirs.getByRole("button", { name: "Create the account" }).click();
    await expect(theirs.getByRole("heading", { name: "Overview" })).toBeVisible();
    await page.reload();
    await expect(invitation).toContainText("Accepted");

    // Found by search, with the team and role the invitation gave.
    await page.getByLabel("Search by name or email").fill(invitee.split("@")[0]!);
    await page.getByRole("button", { name: "Search", exact: true }).click();
    await page.getByRole("link", { name: invitee }).click();
    await expect(page.getByRole("heading", { name: invitee })).toBeVisible();
    await expect(page.getByRole("link", { name: team.name }).first()).toBeVisible();
    await expect(page.getByRole("row").filter({ hasText: "Developer" })).toContainText(team.name);

    // A role across the gateway, given and taken away.
    await page.getByLabel("Give a role across the whole gateway").click();
    await page.getByRole("option", { name: "Viewer", exact: true }).click();
    await page.getByRole("button", { name: "Give it" }).click();
    const viewer = page.getByRole("row").filter({ hasText: "The whole gateway" });
    await expect(viewer).toContainText("Viewer");
    await viewer.getByRole("button", { name: "Take away Viewer" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Take it away" }).click();
    await expect(viewer).toHaveCount(0);

    // A reset link sets a new password, and the old one stops working.
    await page.getByRole("button", { name: "Password reset link" }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Make the link" }).click();
    const resetReveal = page.getByRole("dialog", { name: "Their password reset link" });
    const resetLink = (await resetReveal.getByTestId("secret").textContent())!;
    await resetReveal.getByLabel("I have stored the secret").check();
    await resetReveal.getByRole("button", { name: "Done" }).click();
    const fresh = `${PASSWORD} renewed`;
    await theirs.context().clearCookies();
    await theirs.goto(resetLink);
    await theirs.getByLabel("New password").fill(fresh);
    await theirs.getByLabel("Confirm the password").fill(fresh);
    await theirs.getByRole("button", { name: "Set the password" }).click();
    await expect(theirs.getByText("Your password is set.")).toBeVisible();
    await theirs.close();
    const old = await request.post(`${GATEWAY}/auth/login`, { data: { email: invitee, password: PASSWORD } });
    expect(old.status()).toBe(401);
    const renewed = await request.post(`${GATEWAY}/auth/login`, { data: { email: invitee, password: fresh } });
    expect(renewed.ok()).toBeTruthy();

    // Blocked, they cannot sign in; deleted, they are gone.
    await page.getByRole("button", { name: "Block", exact: true }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Block", exact: true }).click();
    await expect(page.getByRole("heading", { name: invitee }).getByText("Blocked")).toBeVisible();
    expect((await request.post(`${GATEWAY}/auth/login`, { data: { email: invitee, password: fresh } })).status()).toBe(401);
    await page.getByRole("button", { name: "Delete", exact: true }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Delete", exact: true }).click();
    await expect(page).toHaveURL(/\/users$/);
    await page.getByLabel("Search by name or email").fill(invitee);
    await page.getByRole("button", { name: "Search", exact: true }).click();
    await expect(page.getByText("Nobody matches")).toBeVisible();
  });

  test("an invitation not emailed shows its link once, to pass on by hand", async ({ page, request }) => {
    const invitee = freshEmail("by-hand");
    await page.goto("/users");
    await page.getByRole("button", { name: "Invite someone" }).click();
    const dialog = page.getByRole("dialog", { name: "Invite someone" });
    await dialog.getByLabel("Email", { exact: true }).fill(invitee);
    await dialog.getByLabel("Email them the link, if this gateway can send mail").uncheck();
    await dialog.getByRole("button", { name: "Invite them" }).click();
    const reveal = page.getByRole("dialog", { name: "Their invitation link" });
    const link = (await reveal.getByTestId("secret").textContent())!;
    expect(link).toMatch(/\/accept-invitation\?token=/);
    await reveal.getByLabel("I have stored the secret").check();
    await reveal.getByRole("button", { name: "Done" }).click();
    expect((await mail(request)).some((m) => m.to.includes(invitee))).toBeFalsy();
  });

  test("an invitation can be taken back before it is used", async ({ page, request }) => {
    const invitee = freshEmail("revoked");
    const made = await admin(request, "POST", "/admin/v1/invitations", { email: invitee, send_email: false });
    await page.goto("/users");
    // The list runs oldest first; walk to the page holding it, once each page has loaded.
    const card = page.getByTestId("invitations");
    const row = card.getByRole("row").filter({ hasText: invitee });
    await expect(card.getByRole("row").nth(1)).toBeVisible();
    while ((await row.count()) === 0) {
      await card.getByRole("button", { name: "Next" }).click();
      await page.waitForLoadState("networkidle");
    }
    await row.getByRole("button", { name: `Revoke the invitation for ${invitee}` }).click();
    await page.getByRole("alertdialog").getByRole("button", { name: "Revoke", exact: true }).click();
    await expect(row).toContainText("Revoked");
    const accept = await request.post(`${GATEWAY}/auth/invitations/${made.token}/accept`, { data: { password: PASSWORD } });
    expect(accept.ok()).toBeFalsy();
  });

  test("an account for single sign-on has no password until given a reset link", async ({ page, request }) => {
    const someone = freshEmail("sso");
    await page.goto("/users");
    await page.getByRole("button", { name: "Add an account" }).click();
    const dialog = page.getByRole("dialog", { name: "Add an account" });
    await dialog.getByLabel("Email").fill(someone);
    await dialog.getByLabel("Name").fill("Ada Lovelace");
    await dialog.getByRole("button", { name: "Add the account" }).click();
    await expect(page.getByRole("heading", { name: "Ada Lovelace" })).toBeVisible();
    await expect(page.getByText(someone, { exact: true })).toBeVisible();
    // Without a password, signing in fails exactly as a wrong one would.
    expect((await request.post(`${GATEWAY}/auth/login`, { data: { email: someone, password: PASSWORD } })).status()).toBe(401);
  });

  test("people are added from a spreadsheet, with each row's problem shown before and after", async ({ page, request }) => {
    const org = await admin(request, "POST", "/admin/v1/organizations", { name: `Imported into ${Date.now().toString(36)}` });
    const ada = freshEmail("ada");
    const bob = freshEmail("bob");
    const taken = await person(request);
    const csv = `Email,Name\n${ada},"Lovelace, Ada"\n${bob},\nnot-an-address,Nobody\n${ada.toUpperCase()},Twice\n${taken},Already here\n`;

    await page.goto("/users");
    await page.getByRole("button", { name: "Import from CSV" }).click();
    const dialog = page.getByRole("dialog", { name: "Import people" });
    await dialog.getByLabel("CSV file").setInputFiles({ name: "people.csv", mimeType: "text/csv", buffer: Buffer.from(csv) });
    await expect(dialog.getByTestId("import-row-2")).toContainText("Lovelace, Ada");
    await expect(dialog.getByTestId("import-row-4")).toContainText("Not an email address.");
    await expect(dialog.getByTestId("import-row-5")).toContainText("Already in the file above.");
    await dialog.getByLabel("Organization").click();
    await page.getByRole("option", { name: org.name }).click();

    // Three rows look right; the gateway refuses the one already registered.
    await dialog.getByRole("button", { name: "Add 3 people" }).click();
    await expect(dialog.getByTestId("import-summary")).toHaveText("Added 2 people; 1 refused.");
    await expect(dialog.getByTestId("import-row-2")).toContainText("Added");
    await expect(dialog.getByTestId("import-row-6")).not.toContainText("Ready");
    await expect(dialog.getByTestId("import-row-6")).not.toContainText("Added");

    const found = (await admin(request, "GET", `/admin/v1/users?q=${encodeURIComponent(ada)}`)).data;
    expect(found.map((u: { email: string; name: string }) => [u.email, u.name])).toEqual([[ada, "Lovelace, Ada"]]);
    const members = await admin(request, "GET", `/admin/v1/organizations/${org.id}/members`);
    const emails = members.data.map((m: { user?: { email: string }; email?: string }) => m.user?.email ?? m.email);
    expect(emails).toEqual(expect.arrayContaining([ada, bob]));
  });
});
