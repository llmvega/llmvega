#!/usr/bin/env bash
# Measures gateway-added latency against the mock provider (release builds, separate processes).
# Usage: scripts/bench-overhead.sh   (BENCH_N, BENCH_CONCURRENCY, BENCH_REDIS_URL override defaults)
# BENCH_DATABASE_URL=postgres://… (an empty database) measures with a virtual key instead of the master key.
# BENCH_LIMITS=1, with a database, also gives that key a budget and a rate limit, neither of which it reaches.
# BENCH_TELEMETRY=1 also turns on metrics and tracing.
# BENCH_CACHE=memory|disk|redis also turns on the response cache (redis needs BENCH_REDIS_URL).
# BENCH_GUARDRAILS=builtin|webhook also puts a guardrail on every request.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
MOCK_PORT=19998
GW_PORT=14001
KEY="sk-bench-0123456789abcdef0000"
WORK="$(mktemp -d)"
trap 'kill ${MOCK_PID:-} ${GW_PID:-} 2>/dev/null || true; rm -rf "$WORK"' EXIT

cargo build --release -q -p lv-gateway -p lv-mock-provider --examples --bins --manifest-path "$ROOT/Cargo.toml"

MOCK_PORT=$MOCK_PORT "$TARGET_DIR/release/lv-mock-provider" >/dev/null 2>&1 &
MOCK_PID=$!
cat >"$WORK/llmvega.yaml" <<EOF
server: {host: 127.0.0.1, port: $GW_PORT, environment: development}
auth: {master_key: $KEY}
model_groups:
  - name: gpt
    deployments: [{provider: openai, model: mock-gpt, api_base: "http://127.0.0.1:$MOCK_PORT/v1", api_key: mock-key}]
EOF
# Optional: BENCH_REDIS_URL=redis://… measures with routing state shared through Redis.
if [ -n "${BENCH_REDIS_URL:-}" ]; then
  printf 'redis: {url: "%s", namespace: "bench%s"}\n' "$BENCH_REDIS_URL" "$$" >> "$WORK/llmvega.yaml"
fi
if [ -n "${BENCH_DATABASE_URL:-}" ]; then
  printf 'database: {url: "%s"}\n' "$BENCH_DATABASE_URL" >> "$WORK/llmvega.yaml"
  sed -i.bak "s/^auth: .*/auth: {master_key: $KEY, key_pepper: bench-pepper-0123456789abcdefghijklmnop, key_cache_ttl_secs: 60}/" "$WORK/llmvega.yaml"
fi
# A price, or requests cost nothing and the budget's counter is never touched.
if [ -n "${BENCH_LIMITS:-}" ]; then
  sed -i.bak 's/api_key: mock-key}/api_key: mock-key, prices: {input_cost_per_token: "0.000001", output_cost_per_token: "0.000001"}}/' "$WORK/llmvega.yaml"
fi
# BENCH_TELEMETRY=1 turns on metrics and tracing every request. Spans are built and sent to the mock
# provider, which refuses them: the gateway does all of its own work, without a real collector's.
if [ -n "${BENCH_TELEMETRY:-}" ]; then
  printf 'metrics: {enabled: true, public: true}\ntracing: {enabled: true, otlp_endpoint: "http://127.0.0.1:%s/v1/traces", sample_ratio: 1.0}\n' "$MOCK_PORT" >> "$WORK/llmvega.yaml"
fi
# BENCH_CACHE turns on the response cache. Every request is the same one, so after the warm-up this
# measures answering from the cache. Disk and redis are sealed, which needs a pepper.
if [ -n "${BENCH_CACHE:-}" ]; then
  case "$BENCH_CACHE" in
    memory) printf 'cache: {enabled: true}\n' >> "$WORK/llmvega.yaml" ;;
    disk) printf 'cache: {enabled: true, backend: disk, disk_path: "%s/cache"}\n' "$WORK" >> "$WORK/llmvega.yaml" ;;
    redis)
      [ -n "${BENCH_REDIS_URL:-}" ] || { echo "BENCH_CACHE=redis needs BENCH_REDIS_URL" >&2; exit 1; }
      printf 'cache: {enabled: true, backend: redis}\n' >> "$WORK/llmvega.yaml" ;;
    *) echo "BENCH_CACHE is memory, disk or redis" >&2; exit 1 ;;
  esac
  if ! grep -q key_pepper "$WORK/llmvega.yaml"; then
    sed -i.bak "s/^auth: .*/auth: {master_key: $KEY, key_pepper: bench-pepper-0123456789abcdefghijklmnop}/" "$WORK/llmvega.yaml"
  fi
fi
# BENCH_GUARDRAILS=builtin|webhook puts one guardrail on every request, before the call: built in
# (personal data and secrets, inside the gateway), or a webhook to the mock's always-allow endpoint
# with its verdict cache off, so that every request really calls it.
if [ -n "${BENCH_GUARDRAILS:-}" ]; then
  case "$BENCH_GUARDRAILS" in
    builtin) printf 'guardrails: [{name: b, kind: builtin, default_on: true, builtin: {pii: {action: mask}, secrets: {action: block}}}]\n' >> "$WORK/llmvega.yaml" ;;
    webhook) printf 'guardrails: [{name: w, url: "http://127.0.0.1:%s/guardrail", default_on: true, cache_ttl_secs: 0}]\n' "$MOCK_PORT" >> "$WORK/llmvega.yaml" ;;
    *) echo "BENCH_GUARDRAILS is builtin or webhook" >&2; exit 1 ;;
  esac
fi
LV_LOG=error "$TARGET_DIR/release/llmvega" serve --config "$WORK/llmvega.yaml" &
GW_PID=$!
for _ in $(seq 1 50); do curl -sf "http://127.0.0.1:$GW_PORT/readyz" >/dev/null && break; sleep 0.1; done

if [ -n "${BENCH_DATABASE_URL:-}" ]; then
  MASTER="$KEY"
  admin() { curl -sf "http://127.0.0.1:$GW_PORT/admin/v1/$1" -H "Authorization: Bearer $MASTER" -H 'content-type: application/json' -d "$2"; }
  made="$(admin keys '{"name": "bench"}')"
  field() { python3 -c "import json,sys; print(json.load(sys.stdin)['$1'])"; }
  KEY="$(printf '%s' "$made" | field key)"
  if [ -n "${BENCH_LIMITS:-}" ]; then
    KEY_ID="$(printf '%s' "$made" | field id)"
    BUDGET_ID="$(admin budgets '{"name": "bench", "max_budget": "1000000000"}' | field id)"
    admin "budgets/$BUDGET_ID/assignments" "{\"entity_type\": \"key\", \"entity_id\": \"$KEY_ID\"}" >/dev/null
    admin rate_limits "{\"entity_type\": \"key\", \"entity_id\": \"$KEY_ID\", \"rpm\": 1000000000}" >/dev/null
  fi
fi
BENCH_DIRECT="http://127.0.0.1:$MOCK_PORT/v1" BENCH_GATEWAY="http://127.0.0.1:$GW_PORT" BENCH_KEY="$KEY" \
  "$TARGET_DIR/release/examples/overhead"
