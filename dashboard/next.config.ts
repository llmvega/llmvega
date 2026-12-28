import type { NextConfig } from "next";

// The dashboard is the site people open. It serves its own pages and passes `/admin/v1/*` and
// `/auth/*` through to the gateway (src/app/admin/v1 and src/app/auth), so the browser talks to a
// single origin: the gateway's session cookie and CSRF token work without any CORS.
const securityHeaders = [
  { key: "X-Frame-Options", value: "DENY" },
  { key: "X-Content-Type-Options", value: "nosniff" },
  { key: "Referrer-Policy", value: "same-origin" },
  { key: "Permissions-Policy", value: "camera=(), microphone=(), geolocation=()" },
  { key: "Cross-Origin-Opener-Policy", value: "same-origin" },
  // Content-Security-Policy: set per page, with a nonce, in src/middleware.ts.
];

const config: NextConfig = {
  output: "standalone",
  reactStrictMode: true,
  // No image is optimized (the only one, the logo, is a data: URL), so sharp and its LGPL image
  // library are left out of what ships: scripts/js-licences.mjs --standalone checks they are absent.
  images: { unoptimized: true },
  outputFileTracingExcludes: { "*": ["node_modules/sharp/**", "node_modules/@img/**"] },
  poweredByHeader: false,
  async headers() {
    return [{ source: "/:path*", headers: securityHeaders }];
  },
};

export default config;
