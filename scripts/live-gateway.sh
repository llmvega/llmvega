#!/usr/bin/env bash
# Live end-to-end test: real gateway binary in front of the real providers configured in
# $LV_DEV/live.env (OpenAI and/or Anthropic and/or Gemini), driven by official SDKs.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
ENV_FILE="${LV_LIVE_ENV:-${LV_DEV:-$ROOT/.dev}/live.env}"
set -a; . "$ENV_FILE"; set +a
PORT=14002
KEY="sk-live-gateway-0123456789abcdef"
WORK="$(mktemp -d)"; trap 'kill ${GW_PID:-} 2>/dev/null || true; rm -rf "$WORK"' EXIT

# Optional: LV_LIVE_DATABASE_URL=postgres://… (an empty database) also tests stored responses.
pepper=""; stored_yaml=""
if [ -n "${LV_LIVE_DATABASE_URL:-}" ]; then
  pepper=", key_pepper: live-pepper-0123456789abcdefghijklmnop"
  stored_yaml="database: {url: \"$LV_LIVE_DATABASE_URL\"}
responses: {store: true}"
fi
groups=(); yaml="server: {host: 127.0.0.1, port: $PORT, environment: development}
auth: {master_key: $KEY$pepper}
model_groups:"
if [ -n "${LV_LIVE_OPENAI_API_KEY:-}" ]; then groups+=(gpt); yaml+="
  - name: gpt
    deployments: [{provider: openai, model: \"${LV_LIVE_OPENAI_MODEL}\", api_key: \"\${env:LV_LIVE_OPENAI_API_KEY}\"}]"; fi
if [ -n "${LV_LIVE_ANTHROPIC_API_KEY:-}" ]; then groups+=(claude); yaml+="
  - name: claude
    deployments: [{provider: anthropic, model: \"${LV_LIVE_ANTHROPIC_MODEL}\", api_key: \"\${env:LV_LIVE_ANTHROPIC_API_KEY}\"}]"; fi
if [ -n "${LV_LIVE_GEMINI_API_KEY:-}" ] && [ -n "${LV_LIVE_GEMINI_INCLUDE:-}" ]; then groups+=(gemini); yaml+="
  - name: gemini
    deployments: [{provider: gemini, model: \"${LV_LIVE_GEMINI_MODEL}\", api_key: \"\${env:LV_LIVE_GEMINI_API_KEY}\"}]"; fi
fallback_yaml=""
if [ -n "${LV_LIVE_OPENAI_API_KEY:-}" ] && [ -n "${LV_LIVE_ANTHROPIC_API_KEY:-}" ]; then
  # A deliberately non-existent OpenAI model, so every request falls back to Claude.
  yaml+="
  - name: fallback
    deployments: [{provider: openai, model: llmvega-nonexistent-model, api_key: \"\${env:LV_LIVE_OPENAI_API_KEY}\"}]"
  fallback_yaml="routing: {num_retries: 0, fallbacks: {fallback: [claude]}}"
fi
[ ${#groups[@]} -gt 0 ] || { echo "no providers configured in $ENV_FILE"; exit 1; }
printf '%s\n%s\n%s\n' "$yaml" "$fallback_yaml" "$stored_yaml" > "$WORK/llmvega.yaml"

cargo build --release -q -p lv-gateway --manifest-path "$ROOT/Cargo.toml"
"$TARGET_DIR/release/llmvega" check --config "$WORK/llmvega.yaml"
LV_LOG=warn "$TARGET_DIR/release/llmvega" serve --config "$WORK/llmvega.yaml" >"$WORK/gw.log" 2>&1 &
GW_PID=$!
for _ in $(seq 1 50); do curl -sf "http://127.0.0.1:$PORT/readyz" >/dev/null && break; sleep 0.1; done
groups_for_tests=$(IFS=,; echo "${groups[*]}")
[ -n "$fallback_yaml" ] && groups_for_tests="$groups_for_tests,fallback"
# The fallback group is exercised only by test_real_fallback.
LV_LIVE_STORED="$stored_yaml" LV_BASE_URL="http://127.0.0.1:$PORT" LV_KEY="$KEY" LV_LIVE_GROUPS="$groups_for_tests" \
  uv run --quiet --with 'openai[realtime]>=2.8' --with 'anthropic>=0.40' --with httpx --with pytest \
  pytest -q -rA "$ROOT/tests/live" -k "not fallback or real_fallback" "$@" || { echo "--- gateway log ---"; cat "$WORK/gw.log"; exit 1; }
