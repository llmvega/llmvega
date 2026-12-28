// Passes a request through to the gateway, unchanged apart from what a proxy must change.
//
// The browser only ever talks to the dashboard's origin. The gateway's session cookie
// (`lv_session`, HttpOnly, Path=/) and its CSRF token therefore work as they would on the
// gateway itself, and the gateway needs no CORS for the dashboard.

/** Headers that describe one hop, not the request (RFC 9110 §7.6.1), plus ones fetch sets itself. */
const HOP_BY_HOP = new Set([
  "connection",
  "keep-alive",
  "proxy-authenticate",
  "proxy-authorization",
  "te",
  "trailer",
  "transfer-encoding",
  "upgrade",
  "host",
  "content-length",
  // The dashboard decides who forwarded what; a client's own copy is not passed on.
  "forwarded",
  "x-forwarded-host",
  "x-forwarded-proto",
  "x-real-ip",
]);

/** The gateway's address, read on every request so one image serves any deployment. */
export function gatewayUrl(): string {
  const url = process.env.LLMVEGA_API_URL ?? "http://127.0.0.1:4000";
  return url.replace(/\/+$/, "");
}

/**
 * The address of whoever is calling. Only server/entry.mjs can know it: it sees the socket and
 * replaces x-forwarded-for before Next.js runs. Started any other way (such as `next dev`), the
 * header may be the browser's own invention, so nothing is passed on and the gateway sees the
 * dashboard's own address.
 */
function clientAddress(req: Request): string | undefined {
  if (process.env.LLMVEGA_CLIENT_ADDRESS_CHECKED !== "1") return undefined;
  const value = req.headers.get("x-forwarded-for")?.trim();
  return value && !value.includes(",") ? value : undefined;
}

export async function forward(req: Request): Promise<Response> {
  return pass(req, false);
}

/**
 * For the model API (`/v1/*`) and the public model hub: the caller's own key, if any, is all that
 * goes with the request. The dashboard's session cookie and CSRF token are not passed on, so a page
 * calling a model cannot act as the person signed in, and the gateway sets no cookie through it.
 */
export async function forwardWithoutSession(req: Request): Promise<Response> {
  return pass(req, true);
}

async function pass(req: Request, withoutSession: boolean): Promise<Response> {
  const incoming = new URL(req.url);
  const target = `${gatewayUrl()}${incoming.pathname}${incoming.search}`;

  const headers = new Headers();
  req.headers.forEach((value, name) => {
    if (!HOP_BY_HOP.has(name.toLowerCase())) headers.set(name, value);
  });
  if (withoutSession) {
    headers.delete("cookie");
    headers.delete("x-csrf-token");
  }
  const ip = clientAddress(req);
  headers.delete("x-forwarded-for");
  if (ip) headers.set("x-forwarded-for", ip);
  headers.set("x-forwarded-proto", incoming.protocol.replace(":", ""));
  headers.set("x-forwarded-host", incoming.host);

  const hasBody = req.method !== "GET" && req.method !== "HEAD";
  let upstream: Response;
  try {
    upstream = await fetch(target, {
      method: req.method,
      headers,
      body: hasBody ? req.body : undefined,
      // @ts-expect-error: Node's fetch needs this to stream a request body; the DOM type lacks it.
      duplex: hasBody ? "half" : undefined,
      // A sign-on redirect is the browser's to follow, not ours.
      redirect: "manual",
      cache: "no-store",
    });
  } catch {
    return Response.json(
      {
        type: "https://llmvega.com/problems/gateway_unreachable",
        title: "Bad Gateway",
        status: 502,
        code: "gateway_unreachable",
        detail: "The dashboard cannot reach the gateway.",
      },
      { status: 502, headers: { "content-type": "application/problem+json" } },
    );
  }

  const out = new Headers();
  upstream.headers.forEach((value, name) => {
    const lower = name.toLowerCase();
    // fetch has already decoded the body, so its encoding and length no longer apply.
    if (HOP_BY_HOP.has(lower) || lower === "content-encoding" || lower === "set-cookie") return;
    out.set(name, value);
  });
  // Each cookie separately: joined into one header they would be read as one.
  if (!withoutSession) for (const cookie of upstream.headers.getSetCookie()) out.append("set-cookie", cookie);

  return new Response(upstream.body, { status: upstream.status, statusText: upstream.statusText, headers: out });
}
