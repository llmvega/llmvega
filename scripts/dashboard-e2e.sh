#!/usr/bin/env bash
# Runs the dashboard's Playwright workflows against real processes: the mock provider, the gateway
# with a fresh PostgreSQL database, and the production build of the dashboard in front of it.
# Usage: scripts/dashboard-e2e.sh [playwright args]     Needs LV_TEST_DATABASE_URL (a superuser URL).
# With E2E_KEEP=1 it leaves everything running for a look by hand, and prints how to reach it.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
MOCK_PORT="${MOCK_PORT:-19998}"
GW_PORT="${GW_PORT:-14001}"
DASH_PORT="${DASH_PORT:-13001}"
SMTP_PORT="${SMTP_PORT:-19997}"
MASTER="sk-master-e2e-0123456789abcdef"
# Browsers live on the development volume unless told otherwise.
export PLAYWRIGHT_BROWSERS_PATH="${PLAYWRIGHT_BROWSERS_PATH:-${LV_DEV:-$(cd "$(dirname "$0")/.." && pwd)/.dev}/cache/ms-playwright}"
: "${LV_TEST_DATABASE_URL:?set LV_TEST_DATABASE_URL, such as postgres://postgres@127.0.0.1:6432/llmvega_test}"

# A throwaway database owned by the tests' unprivileged role, so row-level security applies.
DB="lv_t_e2e_$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"
ADMIN_URL="$LV_TEST_DATABASE_URL"
SERVER="${ADMIN_URL#*://}"; SERVER="${SERVER#*@}"; SERVER="${SERVER%%/*}"
APP_URL="postgres://lv_test_app:lv_test_app@$SERVER/$DB"

WORK="$(mktemp -d)"
cleanup() {
  if [[ "${E2E_KEEP:-}" == "1" ]]; then return; fi
  kill ${MOCK_PID:-} ${GW_PID:-} ${DASH_PID:-} 2>/dev/null || true
  wait 2>/dev/null || true
  psql "$ADMIN_URL" -qc "DROP DATABASE IF EXISTS $DB WITH (FORCE)" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

psql "$ADMIN_URL" -qc "DO \$\$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'lv_test_app') THEN CREATE ROLE lv_test_app LOGIN PASSWORD 'lv_test_app' NOSUPERUSER NOBYPASSRLS; END IF; END \$\$"
psql "$ADMIN_URL" -qc "CREATE DATABASE $DB OWNER lv_test_app"
# pgvector, where the server has it, enabled by an administrator as an operator would.
psql "${ADMIN_URL%/*}/$DB" -qc "DO \$\$ BEGIN IF EXISTS (SELECT 1 FROM pg_available_extensions WHERE name = 'vector') THEN CREATE EXTENSION IF NOT EXISTS vector; END IF; END \$\$"

cargo build --release -q -p lv-gateway -p lv-mock-provider --manifest-path "$ROOT/Cargo.toml"

MOCK_PORT=$MOCK_PORT MOCK_SMTP_PORT=$SMTP_PORT "$TARGET_DIR/release/lv-mock-provider" >"$WORK/mock.log" 2>&1 &
MOCK_PID=$!

OA="http://127.0.0.1:$MOCK_PORT/v1"
cat >"$WORK/llmvega.yaml" <<YAML
server:
  host: 127.0.0.1
  port: $GW_PORT
  environment: development
  public_url: "http://127.0.0.1:$DASH_PORT"
  # The dashboard passes the browser's address on in x-forwarded-for.
  trusted_proxies: [127.0.0.1/32]
auth:
  master_key: $MASTER
  key_pepper: e2e-pepper-0123456789abcdefghijklmnopqrstuvwxyz
  # Plain http on this machine only; in production the dashboard is served over https.
  session: {secure_cookie: false}
  # Tokens are never presented in these tests, so the keys are never fetched.
  jwt: {issuer: "https://idp.e2e.test", audience: llmvega, jwks_url: "https://idp.e2e.test/jwks"}
# The mock provider takes mail too; the tests read it back from /_mock/mail.
email: {host: 127.0.0.1, port: $SMTP_PORT, tls: none, from: "LLMVega <llmvega@e2e.test>"}
database: {url: "$APP_URL", max_connections: 10}
usage: {flush_ms: 50, wal_dir: "$WORK/wal", store_bodies: true, store_error_messages: true}
model_groups:
  - name: gpt-4o
    deployments: [{id: gpt-4o-a, provider: openai, model: mock-gpt, api_base: "$OA", api_key: mock-key}]
  - name: claude-sonnet
    deployments: [{id: claude-a, provider: openai, model: mock-claude, api_base: "$OA", api_key: mock-key}]
  - name: broken
    deployments: [{id: broken-a, provider: openai, model: mock-fail-503, api_base: "$OA", api_key: mock-key}]
  - name: embed
    deployments: [{id: embed-a, provider: openai, model: mock-words, api_base: "$OA", api_key: mock-key}]
vector_stores: {embedding_model: embed}
routing: {num_retries: 0, retry_backoff_ms: 1}
team_models: {enabled: true, allowed_api_bases: ["$OA"]}
exports: {allowed_destinations: ["http://127.0.0.1:$MOCK_PORT/"]}
model_hub: {public: true, hide: ["broken"]}
YAML

"$TARGET_DIR/release/llmvega" check --config "$WORK/llmvega.yaml"
"$TARGET_DIR/release/llmvega" migrate --config "$WORK/llmvega.yaml"
LV_LOG=warn "$TARGET_DIR/release/llmvega" serve --config "$WORK/llmvega.yaml" >"$WORK/gateway.log" 2>&1 &
GW_PID=$!
for _ in $(seq 1 100); do curl -sf "http://127.0.0.1:$GW_PORT/readyz" >/dev/null && break; sleep 0.1; done
curl -sf "http://127.0.0.1:$GW_PORT/readyz" >/dev/null || { echo "--- gateway log ---"; cat "$WORK/gateway.log"; exit 1; }

cd "$ROOT/dashboard"
NEXT_TELEMETRY_DISABLED=1 npx next build >"$WORK/build.log" 2>&1 || { cat "$WORK/build.log"; exit 1; }
# The standalone server serves static files only from beside itself.
rm -rf .next/standalone/.next/static && cp -R .next/static .next/standalone/.next/static
cp server/entry.mjs server/client-address.mjs .next/standalone/
PORT=$DASH_PORT HOSTNAME=127.0.0.1 LLMVEGA_API_URL="http://127.0.0.1:$GW_PORT" NODE_ENV=production \
  node .next/standalone/entry.mjs >"$WORK/dashboard.log" 2>&1 &
DASH_PID=$!
for _ in $(seq 1 100); do curl -sf "http://127.0.0.1:$DASH_PORT/login" >/dev/null && break; sleep 0.1; done

export E2E_BASE_URL="http://127.0.0.1:$DASH_PORT" E2E_GATEWAY_URL="http://127.0.0.1:$GW_PORT" E2E_MASTER_KEY="$MASTER" E2E_MOCK_URL="$OA" E2E_MOCK_ROOT="http://127.0.0.1:$MOCK_PORT"
if [[ "${E2E_KEEP:-}" == "1" ]]; then
  echo "dashboard: $E2E_BASE_URL  gateway: $E2E_GATEWAY_URL  master key: $MASTER  logs: $WORK"
  echo "stop with: kill $MOCK_PID $GW_PID $DASH_PID; psql \"$ADMIN_URL\" -c 'DROP DATABASE $DB WITH (FORCE)'"
  exit 0
fi
npx playwright test "$@" || {
  echo "--- gateway log (last 80 lines) ---"; tail -80 "$WORK/gateway.log"
  echo "--- dashboard log (last 40 lines) ---"; tail -40 "$WORK/dashboard.log"
  exit 1
}
