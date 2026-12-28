import { expect, type APIRequestContext, type Page } from "@playwright/test";

export const GATEWAY = process.env.E2E_GATEWAY_URL ?? "http://127.0.0.1:14001";
export const MASTER = process.env.E2E_MASTER_KEY ?? "sk-master-e2e-0123456789abcdef";
export const PASSWORD = "a long enough passphrase 42";
export const MOCK = process.env.E2E_MOCK_ROOT ?? "http://127.0.0.1:19998";

/** Mail the mock provider's mail server has taken. */
export async function mail(request: APIRequestContext): Promise<{ to: string[]; subject: string; body: string }[]> {
  return (await request.get(`${MOCK}/_mock/mail`)).json();
}

let n = 0;
/** An address no earlier test used. */
export function freshEmail(who = "person") {
  return `${who}-${Date.now().toString(36)}-${n++}@e2e.test`;
}

/** Calls the gateway's management API directly with the master key. */
export async function admin(request: APIRequestContext, method: "GET" | "POST" | "PUT" | "PATCH" | "DELETE", path: string, body?: unknown) {
  const resp = await request.fetch(`${GATEWAY}${path}`, {
    method,
    headers: { authorization: `Bearer ${MASTER}` },
    data: body,
  });
  expect(resp.ok(), `${method} ${path}: ${resp.status()} ${await resp.text()}`).toBeTruthy();
  return resp.status() === 204 ? null : resp.json();
}

/** An invitation's token, made with the master key without sending mail. */
export async function invite(request: APIRequestContext, email: string, role = "owner") {
  const made = await admin(request, "POST", "/admin/v1/invitations", { email, role, send_email: false });
  return made.token as string;
}

/** A person with an account, made by accepting an invitation through the API. */
export async function person(request: APIRequestContext, role = "owner") {
  const email = freshEmail(role);
  const token = await invite(request, email, role);
  const resp = await request.post(`${GATEWAY}/auth/invitations/${token}/accept`, { data: { password: PASSWORD } });
  expect(resp.status()).toBe(201);
  return email;
}

/** Signs in through the dashboard's own sign-in page. */
export async function signIn(page: Page, email: string, password = PASSWORD) {
  await page.goto("/login");
  await page.getByLabel("Email").fill(email);
  await page.getByLabel("Password").fill(password);
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page.getByRole("heading", { name: "Overview" })).toBeVisible();
}

/** A chat request straight to the gateway with a virtual key. */
export async function chat(request: APIRequestContext, key: string, model: string) {
  return request.post(`${GATEWAY}/v1/chat/completions`, {
    headers: { authorization: `Bearer ${key}` },
    data: { model, messages: [{ role: "user", content: "hello from the dashboard tests" }] },
  });
}
