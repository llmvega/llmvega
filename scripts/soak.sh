#!/usr/bin/env bash
# Soak test: steady mixed traffic through release gateways for a long while, watching for leaks.
# Usage: SOAK_DATABASE_URL=postgres://…/an_empty_database scripts/soak.sh
#   SOAK_SECS (default 3600), SOAK_CONCURRENCY (32 in all), SOAK_UPSTREAM_MS (50: the mock provider's
#   delay), SOAK_REDIS_URL (routing state, limits and usage through Redis), SOAK_INSTANCES (1; more
#   needs SOAK_REDIS_URL, and they share it and the database), SOAK_MAX_GROWTH (1.5), SOAK_OUT (a
#   directory for the results).
# Each gateway runs as in production: a virtual key with a budget and a rate limit it never reaches,
# a priced model, metrics on, usage recorded to the database. Every minute it notes each gateway's
# memory, open files and usage events, and the database connections. It fails if any answer was
# wrong, if any gateway's memory at the end is more than SOAK_MAX_GROWTH times what it was after the
# first ten minutes, or if once traffic stops any usage event is lost or not written.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
: "${SOAK_DATABASE_URL:?SOAK_DATABASE_URL names an empty database}"
SECS="${SOAK_SECS:-3600}"
UPSTREAM_MS="${SOAK_UPSTREAM_MS:-50}"
MAX_GROWTH="${SOAK_MAX_GROWTH:-1.5}"
INSTANCES="${SOAK_INSTANCES:-1}"
if [ "$INSTANCES" -gt 1 ] && [ -z "${SOAK_REDIS_URL:-}" ]; then
  echo "SOAK_INSTANCES above 1 needs SOAK_REDIS_URL, for the instances to share state" >&2
  exit 1
fi
MOCK_PORT=19997
FIRST_PORT=14002
MASTER="sk-soak-0123456789abcdef0000"
WORK="$(mktemp -d)"
OUT="${SOAK_OUT:-$WORK}"
mkdir -p "$OUT"
PIDS=()
trap 'kill ${MOCK_PID:-} ${PIDS[*]:-} ${LOAD_PID:-} 2>/dev/null || true; rm -rf "$WORK"/wal-*' EXIT

cargo build --release -q -p lv-gateway -p lv-mock-provider --examples --bins --manifest-path "$ROOT/Cargo.toml"

MOCK_PORT=$MOCK_PORT "$TARGET_DIR/release/lv-mock-provider" >/dev/null 2>&1 &
MOCK_PID=$!
PRICES='prices: {input_cost_per_token: "0.000001", output_cost_per_token: "0.000001"}'
PORTS=()
for i in $(seq 1 "$INSTANCES"); do
  port=$((FIRST_PORT + i - 1))
  PORTS+=("$port")
  cat >"$WORK/llmvega-$i.yaml" <<EOF
server: {host: 127.0.0.1, port: $port, environment: development}
auth: {master_key: $MASTER, key_pepper: soak-pepper-0123456789abcdefghijklmnop, key_cache_ttl_secs: 60}
database: {url: "$SOAK_DATABASE_URL"}
usage: {wal_dir: "$WORK/wal-$i"}
metrics: {enabled: true, public: true}
model_groups:
  - name: gpt
    deployments: [{provider: openai, model: mock-gpt-slow-$UPSTREAM_MS, api_base: "http://127.0.0.1:$MOCK_PORT/v1", api_key: mock-key, $PRICES}]
  - name: cut
    deployments: [{provider: openai, model: mock-midfail-slow-$UPSTREAM_MS, api_base: "http://127.0.0.1:$MOCK_PORT/v1", api_key: mock-key, $PRICES}]
EOF
  if [ -n "${SOAK_REDIS_URL:-}" ]; then
    printf 'redis: {url: "%s", namespace: "soak%s"}\n' "$SOAK_REDIS_URL" "$$" >> "$WORK/llmvega-$i.yaml"
  fi
  LV_LOG=warn "$TARGET_DIR/release/llmvega" serve --config "$WORK/llmvega-$i.yaml" >"$OUT/gateway-$i.log" 2>&1 &
  PIDS+=("$!")
  # The first instance migrates the database; the others start once it is ready.
  for _ in $(seq 1 100); do curl -sf "http://127.0.0.1:$port/readyz" >/dev/null && break; sleep 0.2; done
  curl -sf "http://127.0.0.1:$port/readyz" >/dev/null || { cat "$OUT/gateway-$i.log"; exit 1; }
done

admin() { curl -sf "http://127.0.0.1:$FIRST_PORT/admin/v1/$1" -H "Authorization: Bearer $MASTER" -H 'content-type: application/json' -d "$2"; }
field() { python3 -c "import json,sys; print(json.load(sys.stdin)['$1'])"; }
made="$(admin keys '{"name": "soak"}')"
KEY="$(printf '%s' "$made" | field key)"
KEY_ID="$(printf '%s' "$made" | field id)"
BUDGET_ID="$(admin budgets '{"name": "soak", "max_budget": "1000000000"}' | field id)"
admin "budgets/$BUDGET_ID/assignments" "{\"entity_type\": \"key\", \"entity_id\": \"$KEY_ID\"}" >/dev/null
admin rate_limits "{\"entity_type\": \"key\", \"entity_id\": \"$KEY_ID\", \"rpm\": 1000000000}" >/dev/null

# Sums a metric over every instance.
metric() {
  local total=0 v port
  for port in "${PORTS[@]}"; do
    v="$(curl -sf "http://127.0.0.1:$port/metrics" | awk -v m="$1" '$1 == m {print $2; f=1} END {if (!f) print 0}')"
    total=$((total + ${v%.*}))
  done
  echo "$total"
}
db_conns() { psql "$SOAK_DATABASE_URL" -Atc "select count(*) from pg_stat_activity where datname = current_database() and pid <> pg_backend_pid()"; }
sample() {
  local i=0 pid
  for pid in "${PIDS[@]}"; do
    i=$((i + 1))
    printf '%s\t%s\t%s\t%s\n' "$1" "$i" "$(ps -o rss= -p "$pid" | tr -d ' ')" "$(lsof -p "$pid" 2>/dev/null | wc -l | tr -d ' ')" >>"$OUT/instances.tsv"
  done
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$(db_conns)" \
    "$(metric 'llmvega_usage_events{outcome="emitted"}')" "$(metric 'llmvega_usage_events{outcome="written"}')" \
    "$(metric 'llmvega_usage_events{outcome="lost"}')" "$(metric llmvega_usage_queue_depth)" >>"$OUT/process.tsv"
}

echo "gateways ${PIDS[*]} on ports ${PORTS[*]}; output in $OUT"
printf 'secs\tinstance\trss_kb\topen_files\n' >"$OUT/instances.tsv"
printf 'secs\tdb_conns\tusage_emitted\tusage_written\tusage_lost\tusage_queued\n' >"$OUT/process.tsv"
GATEWAYS="$(printf 'http://127.0.0.1:%s,' "${PORTS[@]}")"
SOAK_GATEWAY="${GATEWAYS%,}" SOAK_KEY="$KEY" SOAK_SECS="$SECS" \
  "$TARGET_DIR/release/examples/soak" >"$OUT/load.tsv" 2>&1 &
LOAD_PID=$!
start=$(date +%s)
while kill -0 "$LOAD_PID" 2>/dev/null; do
  sample $(( $(date +%s) - start ))
  sleep 60
done
load_ok=0
wait "$LOAD_PID" || load_ok=$?
LOAD_PID=

# Traffic has stopped: give the usage pipelines time to write everything they hold.
for _ in $(seq 1 60); do
  [ "$(metric 'llmvega_usage_queue_depth')" = 0 ] && \
    [ "$(metric 'llmvega_usage_events{outcome="emitted"}')" = "$(metric 'llmvega_usage_events{outcome="written"}')" ] && break
  sleep 1
done
sample "$(( $(date +%s) - start ))"

grep -v -E "^(sent|unexpected)" "$OUT/load.tsv" | column -t -s $'\t'; grep -E "^(sent|unexpected)" "$OUT/load.tsv" || true; echo
column -t -s $'\t' "$OUT/process.tsv"; echo
python3 - "$OUT" "$MAX_GROWTH" "$load_ok" <<'PY'
import csv, sys
out, growth, load_ok = sys.argv[1], float(sys.argv[2]), int(sys.argv[3])
rows = list(csv.DictReader(open(f"{out}/process.tsv"), delimiter="\t"))
inst = list(csv.DictReader(open(f"{out}/instances.tsv"), delimiter="\t"))
problems = []
if load_ok:
    problems.append("some answers were not what their request should get (see load.tsv)")
for i in sorted({r["instance"] for r in inst}):
    mine = [r for r in inst if r["instance"] == i]
    settled = [r for r in mine if int(r["secs"]) >= 600] or mine[1:] or mine
    base, last = int(settled[0]["rss_kb"]), int(mine[-1]["rss_kb"])
    peak = max(int(r["rss_kb"]) for r in settled)
    print(f"instance {i}: memory {base} kB after warm-up, peak {peak} kB, {last} kB at the end")
    if last > base * growth:
        problems.append(f"instance {i}'s memory grew from {base} kB to {last} kB, more than {growth}x")
end = rows[-1]
if int(end["usage_lost"]) != 0:
    problems.append(f"{end['usage_lost']} usage events lost")
if end["usage_emitted"] != end["usage_written"]:
    problems.append(f"usage written {end['usage_written']} of {end['usage_emitted']}")
print(f"usage {end['usage_written']} of {end['usage_emitted']} written")
if problems:
    print("SOAK FAILED: " + "; ".join(problems))
    sys.exit(1)
print("soak: OK")
PY
