#!/usr/bin/env bash
# Starts the mock provider and the gateway as real processes, then runs the official-SDK
# contract tests against them. Usage: scripts/contract-test.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
MOCK_PORT="${MOCK_PORT:-19999}"
GW_PORT="${GW_PORT:-14000}"
KEY="sk-contract-0123456789abcdef"
WORK="$(mktemp -d)"
trap 'kill ${MOCK_PID:-} ${GW_PID:-} 2>/dev/null || true; rm -rf "$WORK"' EXIT

cargo build --release -q -p lv-gateway -p lv-mock-provider --manifest-path "$ROOT/Cargo.toml"

MOCK_PORT=$MOCK_PORT "$TARGET_DIR/release/lv-mock-provider" >"$WORK/mock.log" 2>&1 &
MOCK_PID=$!

OA="http://127.0.0.1:$MOCK_PORT/v1"
# Test-only service account pointing at the mock token endpoint (key: crates/lv-providers/tests/fixtures).
python3 - "$ROOT/crates/lv-providers/tests/fixtures/test-service-account-key.pem" "$MOCK_PORT" > "$WORK/sa.json" <<'PY'
import json, sys
print(json.dumps({"type": "service_account", "project_id": "contract-proj", "client_email": "contract@contract-proj.iam.gserviceaccount.com",
                  "private_key": open(sys.argv[1]).read(), "token_uri": f"http://127.0.0.1:{sys.argv[2]}/google/token"}))
PY
AN="http://127.0.0.1:$MOCK_PORT"
cat >"$WORK/llmvega.yaml" <<EOF
server: {host: 127.0.0.1, port: $GW_PORT, environment: development}
auth: {master_key: $KEY}
model_groups:
  - name: gpt
    deployments: [{provider: openai, model: mock-gpt, api_base: "$OA", api_key: mock-key}]
  - name: claude
    deployments: [{provider: anthropic, model: mock-claude, api_base: "$AN", api_key: mock-key}]
  - name: tools
    deployments: [{provider: openai, model: mock-tool, api_base: "$OA", api_key: mock-key}]
  - name: limited
    deployments: [{provider: openai, model: mock-fail-429, api_base: "$OA", api_key: mock-key}]
  - name: tiny-nofallback
    deployments: [{provider: openai, model: mock-context, api_base: "$OA", api_key: mock-key}]
  - name: broken
    deployments: [{provider: openai, model: mock-fail-503, api_base: "$OA", api_key: mock-key}]
  - name: gemini
    deployments: [{provider: gemini, model: mock-gemini, api_base: "$AN", api_key: mock-key}]
  - name: bedrock
    deployments: [{provider: bedrock, model: "anthropic.mock-v1:0", api_base: "$AN", region: us-east-1, credentials: {aws_access_key_id: AKID, aws_secret_access_key: secret}}]
  - name: cohere
    deployments: [{provider: cohere, model: mock-command, api_base: "$AN", api_key: mock-key}]
  - name: ollama
    deployments: [{provider: ollama, model: mock-llama, api_base: "$AN"}]
  - name: vertex-gemini
    deployments: [{provider: vertex_ai, model: gemini-2.5-flash, api_base: "$AN", region: us-central1, credentials: {vertex_credentials: "$WORK/sa.json"}}]
  - name: vertex-claude
    deployments: [{provider: vertex_ai, model: claude-sonnet-4, api_base: "$AN", region: us-east5, credentials: {vertex_credentials: "$WORK/sa.json"}}]
  - name: replicate
    deployments: [{provider: replicate, model: meta/mock-poll, api_base: "$AN", api_key: mock-key}]
  - name: azure
    deployments: [{provider: azure, model: mock-deployment, api_base: "$AN", credentials: {azure_tenant_id: t1, azure_client_id: c1, azure_client_secret: mock-key, azure_authority_host: "$AN/azure"}}]
routing:
  num_retries: 1
  retry_backoff_ms: 1
  fallbacks: {broken: [claude]}
EOF

"$TARGET_DIR/release/llmvega" check --config "$WORK/llmvega.yaml"
LV_LOG=warn "$TARGET_DIR/release/llmvega" serve --config "$WORK/llmvega.yaml" >"$WORK/gateway.log" 2>&1 &
GW_PID=$!

for _ in $(seq 1 50); do
  curl -sf "http://127.0.0.1:$GW_PORT/readyz" >/dev/null && break
  sleep 0.1
done

LV_BASE_URL="http://127.0.0.1:$GW_PORT" LV_KEY="$KEY" \
  uv run --quiet --with 'openai>=1.40' --with 'anthropic>=0.40' --with google-genai --with pytest pytest -q "$ROOT/tests/contract" || {
    echo "--- gateway log ---"; cat "$WORK/gateway.log"; exit 1;
  }
