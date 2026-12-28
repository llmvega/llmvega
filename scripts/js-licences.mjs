#!/usr/bin/env node
// Checks the licences of the dashboard's production packages (what ships in its image) against the
// same allow-list as deny.toml, and with --notices prints their licence texts for the third-party
// notices; with --standalone it also checks the built dashboard leaves out what must not ship.
// Usage: node scripts/js-licences.mjs [--standalone] [--notices]
import { execFileSync } from "node:child_process";
import { readFileSync, readdirSync, existsSync } from "node:fs";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const ALLOWED = new Set([
  "Apache-2.0", "MIT", "MIT-0", "BSD-2-Clause", "BSD-3-Clause", "ISC", "0BSD", "Zlib",
  "Unicode-3.0", "CC0-1.0", "BlueOak-1.0.0", "CC-BY-4.0", "Python-2.0",
]);
const dashboard = join(dirname(fileURLToPath(import.meta.url)), "..", "dashboard");
// npm exits with an error over extraneous packages in a working copy, but still prints the tree.
let listing;
try {
  listing = execFileSync("npm", ["ls", "--all", "--omit=dev", "--json", "--long"], { cwd: dashboard, maxBuffer: 64 << 20, stdio: ["ignore", "pipe", "ignore"] });
} catch (e) {
  if (!e.stdout?.length) throw e;
  listing = e.stdout;
}
const tree = JSON.parse(listing.toString());
const seen = new Map();
(function walk(deps) {
  for (const [name, d] of Object.entries(deps ?? {})) {
    if (!d.path || seen.has(d.path)) continue;
    seen.set(d.path, { name, version: d.version, path: d.path });
    walk(d.dependencies);
  }
})(tree.dependencies);

// An SPDX expression is allowed when every OR choice it offers has one allowed, and every AND part is.
function allowed(expr) {
  const e = expr.replace(/[()]/g, " ").trim();
  if (/ OR /.test(e)) return e.split(/ OR /).some((x) => allowed(x));
  if (/ AND /.test(e)) return e.split(/ AND /).every((x) => allowed(x));
  return ALLOWED.has(e.trim());
}
// Installed for the build but never shipped: next.config.ts keeps them out of the standalone output.
const NOT_SHIPPED = [/^sharp$/, /^@img\//];
const shipped = (name) => !NOT_SHIPPED.some((re) => re.test(name));
if (process.argv.includes("--standalone")) {
  const standalone = join(dashboard, ".next", "standalone", "node_modules");
  const found = [];
  for (const entry of existsSync(standalone) ? readdirSync(standalone) : []) {
    const names = entry.startsWith("@") ? readdirSync(join(standalone, entry)).map((n) => `${entry}/${n}`) : [entry];
    found.push(...names.filter((n) => !shipped(n)));
  }
  if (!existsSync(standalone)) {
    console.error("no standalone build: run `npx next build` in dashboard/ first");
    process.exit(1);
  }
  if (found.length) {
    console.error(`packages that must not ship are in the standalone build: ${found.join(", ")}`);
    process.exit(1);
  }
}
const notices = process.argv.includes("--notices");
const bad = [];
const out = [];
for (const { name, version, path } of [...seen.values()].filter((p) => shipped(p.name)).sort((a, b) => a.name.localeCompare(b.name))) {
  const pkg = JSON.parse(readFileSync(join(path, "package.json"), "utf8"));
  let licence = pkg.license ?? (Array.isArray(pkg.licenses) ? pkg.licenses.map((l) => l.type).join(" OR ") : undefined);
  if (typeof licence === "object" && licence) licence = licence.type;
  if (!licence || !allowed(String(licence))) bad.push(`${name}@${version}: ${licence ?? "no licence"}`);
  if (notices) {
    const file = readdirSync(path).find((f) => /^(licen[cs]e|copying|notice)(\..*)?$/i.test(f));
    out.push(`## ${name} ${version} (${licence})\n\n${file && existsSync(join(path, file)) ? readFileSync(join(path, file), "utf8").trim() : "(no licence file in the package)"}\n`);
  }
}
if (bad.length) {
  console.error(`packages under licences not on the allow-list:\n  ${bad.join("\n  ")}`);
  process.exit(1);
}
if (notices) console.log(out.join("\n"));
else console.log(`js-licences: OK (${seen.size} packages)`);
