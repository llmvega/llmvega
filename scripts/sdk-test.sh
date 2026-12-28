#!/usr/bin/env bash
# Runs the Python SDK's tests: unit tests on their own; the built-in router (the Rust core, built
# with maturin) against the mock provider; then the client against the gateway with a fresh
# PostgreSQL database in front of the mock.
# Usage: scripts/sdk-test.sh [pytest args]     Needs LV_TEST_DATABASE_URL (a superuser URL).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
MOCK_PORT="${MOCK_PORT:-19996}"
GW_PORT="${GW_PORT:-14002}"
# Where tests/gateway serves a provider of its own (llmvega.custom.serve) for the gateway to call.
CUSTOM_PORT="${CUSTOM_PORT:-19997}"
MASTER="sk-master-sdk-0123456789abcdef"
: "${LV_TEST_DATABASE_URL:?set LV_TEST_DATABASE_URL, such as postgres://postgres@127.0.0.1:6432/llmvega_test}"

DB="lv_t_sdk_$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"
ADMIN_URL="$LV_TEST_DATABASE_URL"
SERVER="${ADMIN_URL#*://}"; SERVER="${SERVER#*@}"; SERVER="${SERVER%%/*}"
APP_URL="postgres://lv_test_app:lv_test_app@$SERVER/$DB"

WORK="$(mktemp -d)"
cleanup() {
  kill ${MOCK_PID:-} ${GW_PID:-} 2>/dev/null || true
  wait 2>/dev/null || true
  psql "$ADMIN_URL" -qc "DROP DATABASE IF EXISTS $DB WITH (FORCE)" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

PY="$(uv python find 3.13)"
PYTEST=(uv run --quiet --no-project --python "$PY" --with 'httpx>=0.27' --with 'pydantic>=2.6' --with pytest --with pytest-asyncio
        python -m pytest -q -p no:cacheprovider)
cd "$ROOT/sdk/python"

# Unit tests need nothing running.
"${PYTEST[@]}" tests/unit "$@"

# The core, built for this Python and copied into the package as an editable install would.
maturin build -q --profile dev -i "$PY" -o "$WORK/wheels"
unzip -o -q -j "$WORK"/wheels/*.whl 'llmvega/_core*' -d llmvega/

psql "$ADMIN_URL" -qc "DO \$\$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'lv_test_app') THEN CREATE ROLE lv_test_app LOGIN PASSWORD 'lv_test_app' NOSUPERUSER NOBYPASSRLS; END IF; END \$\$"
psql "$ADMIN_URL" -qc "CREATE DATABASE $DB OWNER lv_test_app"
# Vector stores need pgvector, which only a superuser can enable.
psql "${ADMIN_URL%/*}/$DB" -qc "CREATE EXTENSION IF NOT EXISTS vector"

cargo build --release -q -p lv-gateway -p lv-mock-provider --manifest-path "$ROOT/Cargo.toml"

MOCK_PORT=$MOCK_PORT "$TARGET_DIR/release/lv-mock-provider" >"$WORK/mock.log" 2>&1 &
MOCK_PID=$!
for _ in $(seq 1 50); do
  curl -s "http://127.0.0.1:$MOCK_PORT/_mock/requests" >/dev/null && break
  sleep 0.1
done

LV_MOCK_URL="http://127.0.0.1:$MOCK_PORT" "${PYTEST[@]}" tests/core "$@"

OA="http://127.0.0.1:$MOCK_PORT/v1"
AN="http://127.0.0.1:$MOCK_PORT"
S="http://127.0.0.1:$MOCK_PORT/search"
cat >"$WORK/llmvega.yaml" <<YAML
server: {host: 127.0.0.1, port: $GW_PORT, environment: development}
auth: {master_key: $MASTER, key_pepper: sdk-pepper-0123456789abcdefghijklmnopqrstuvwxyz}
database: {url: "$APP_URL", max_connections: 10}
usage: {flush_ms: 10, wal_dir: "$WORK/wal"}
files: {batch_poll_secs: 1}
vector_stores: {embedding_model: embed, ocr_model: ocr}
search_tools:
  - {name: web, provider: perplexity, api_key: mock-key, api_base: "$S/perplexity", cost_per_query: "0.01", available_to_all: true}
model_groups:
  - name: gpt
    deployments: [{id: gpt-1, provider: openai, model: mock-gpt, api_base: "$OA", api_key: mock-key, prices: {input_cost_per_token: "0.001", output_cost_per_token: "0.002"}}]
  - name: tools
    deployments: [{provider: openai, model: mock-tool, api_base: "$OA", api_key: mock-key}]
  - name: claude
    deployments: [{provider: anthropic, model: mock-claude, api_base: "$AN", api_key: mock-key}]
  - name: tiny
    deployments: [{provider: openai, model: mock-context, api_base: "$OA", api_key: mock-key}]
  - name: limited
    deployments: [{provider: openai, model: mock-fail-429, api_base: "$OA", api_key: mock-key}]
  - name: embed
    deployments: [{provider: openai, model: mock-words, api_base: "$OA", api_key: mock-key}]
  - name: ocr
    deployments: [{provider: mistral, model: mistral-ocr-latest, api_base: "$OA", api_key: mock-key, prices: {ocr_cost_per_page: "0.002"}}]
  - name: mine
    deployments: [{provider: custom_llm, model: echo-1, api_base: "http://127.0.0.1:$CUSTOM_PORT/v1", api_key: custom-secret}]
  - name: sora-2
    deployments: [{provider: openai, model: sora-2-2025, api_base: "$OA", api_key: mock-key, prices: {output_cost_per_second: "0.1"}}]
routing:
  num_retries: 0
YAML

"$TARGET_DIR/release/llmvega" check --config "$WORK/llmvega.yaml"
LV_LOG=warn "$TARGET_DIR/release/llmvega" serve --config "$WORK/llmvega.yaml" >"$WORK/gateway.log" 2>&1 &
GW_PID=$!

for _ in $(seq 1 100); do
  curl -sf "http://127.0.0.1:$GW_PORT/readyz" >/dev/null && break
  sleep 0.1
done

LV_BASE_URL="http://127.0.0.1:$GW_PORT" LV_MASTER_KEY="$MASTER" LV_MOCK_URL="http://127.0.0.1:$MOCK_PORT" LV_CUSTOM_PORT="$CUSTOM_PORT" \
  "${PYTEST[@]}" tests/gateway "$@" || {
    echo "--- gateway log ---"; tail -50 "$WORK/gateway.log"; exit 1;
  }
