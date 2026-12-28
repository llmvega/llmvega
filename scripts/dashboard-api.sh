#!/usr/bin/env bash
# Generates the dashboard's typed API client from the gateway's OpenAPI document.
# Usage: scripts/dashboard-api.sh [--check]   (--check fails if the committed types are stale)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/dashboard/src/lib/api/schema.d.ts"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

cargo run -q -p lv-gateway --manifest-path "$ROOT/Cargo.toml" -- openapi > "$WORK/openapi.json"
(cd "$ROOT/dashboard" && npx --no-install openapi-typescript "$WORK/openapi.json" --default-non-nullable false -o "$WORK/schema.d.ts" >/dev/null)

if [[ "${1:-}" == "--check" ]]; then
  cmp -s "$WORK/schema.d.ts" "$OUT" || { echo "dashboard/src/lib/api/schema.d.ts is stale: run scripts/dashboard-api.sh"; exit 1; }
else
  cp "$WORK/schema.d.ts" "$OUT"
fi
