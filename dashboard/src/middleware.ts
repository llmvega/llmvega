import { NextResponse, type NextRequest } from "next/server";

// Every page gets a Content-Security-Policy with a nonce made for that response: only scripts
// carrying it run, and those may load others ('strict-dynamic'). Next.js puts the nonce on its own
// scripts when it renders a page (the root layout reads it, so every page is rendered per request),
// so no inline script needs to be allowed. Styles still allow inline ones, as React's style
// attributes and the toast library need them; a style cannot run code.
function contentSecurityPolicy(nonce: string, development: boolean): string {
  return [
    "default-src 'self'",
    `script-src 'self' 'nonce-${nonce}' 'strict-dynamic'${development ? " 'unsafe-eval'" : ""}`,
    "style-src 'self' 'unsafe-inline'",
    "img-src 'self' data: blob:",
    "font-src 'self'",
    "connect-src 'self'",
    "frame-ancestors 'none'",
    "form-action 'self'",
    "base-uri 'self'",
    "object-src 'none'",
  ].join("; ");
}

export function middleware(request: NextRequest) {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  const nonce = btoa(String.fromCharCode(...bytes));
  const policy = contentSecurityPolicy(nonce, process.env.NODE_ENV === "development");
  // Next.js reads the nonce from the policy on the request; the layout reads it from x-nonce.
  const headers = new Headers(request.headers);
  headers.set("x-nonce", nonce);
  headers.set("Content-Security-Policy", policy);
  const response = NextResponse.next({ request: { headers } });
  response.headers.set("Content-Security-Policy", policy);
  return response;
}

export const config = {
  // Pages only: not the gateway's routes passed through (they keep the request as it came), nor
  // built files.
  matcher: ["/((?!admin/v1|auth/|v1/|public/|_next/static|_next/image|favicon.ico|icon.svg).*)"],
};
