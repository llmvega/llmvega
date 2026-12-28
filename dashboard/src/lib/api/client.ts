import createClient, { type Middleware } from "openapi-fetch";
import type { components, paths } from "./schema";

export type Schemas = components["schemas"];

/** An error from the management API, in its problem+json shape (or one made for a failure to reach it). */
export class ApiError extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    readonly detail: string,
  ) {
    super(detail);
    this.name = "ApiError";
  }

  /** Something the person can do nothing about by trying again. */
  get isClientError() {
    return this.status >= 400 && this.status < 500;
  }
}

function problemOf(status: number, body: unknown): ApiError {
  if (body && typeof body === "object") {
    const p = body as { code?: unknown; detail?: unknown; title?: unknown };
    const detail = typeof p.detail === "string" && p.detail ? p.detail : typeof p.title === "string" ? p.title : "";
    return new ApiError(status, typeof p.code === "string" ? p.code : "error", detail || `Request failed (${status})`);
  }
  return new ApiError(status, "error", `Request failed (${status})`);
}

// The session's CSRF token, sent as `x-csrf-token` with every request that changes something.
let csrfToken: string | undefined;
export function setCsrfToken(token: string | undefined) {
  csrfToken = token;
}

// Told when the gateway says the session has ended, so the app can send the person to sign in.
type SignedOutListener = () => void;
const signedOutListeners = new Set<SignedOutListener>();
export function onSignedOut(listener: SignedOutListener): () => void {
  signedOutListeners.add(listener);
  return () => signedOutListeners.delete(listener);
}

const SAFE = new Set(["GET", "HEAD", "OPTIONS"]);

const session: Middleware = {
  onRequest({ request }) {
    if (!SAFE.has(request.method) && csrfToken) request.headers.set("x-csrf-token", csrfToken);
    return request;
  },
  onResponse({ request, response }) {
    // A 401 from the management API means the session is gone; from /auth/* it is an answer.
    if (response.status === 401 && new URL(request.url).pathname.startsWith("/admin/")) {
      signedOutListeners.forEach((l) => l());
    }
    return response;
  },
};

function origin() {
  return typeof window === "undefined" ? "http://localhost" : window.location.origin;
}

export const api = createClient<paths>({ baseUrl: origin(), credentials: "same-origin" });
api.use(session);

/**
 * The data of an openapi-fetch result, or an ApiError. Use it inside query and mutation functions:
 * `queryFn: () => data(api.GET("/admin/v1/keys", { params }))`.
 */
export async function data<T>(
  call: Promise<{ data?: T; error?: unknown; response: Response }>,
): Promise<T> {
  let result: { data?: T; error?: unknown; response: Response };
  try {
    result = await call;
  } catch {
    throw new ApiError(0, "network", "Cannot reach the server. Check your connection and try again.");
  }
  const { data, error, response } = result;
  if (!response.ok) throw problemOf(response.status, error);
  return data as T;
}
