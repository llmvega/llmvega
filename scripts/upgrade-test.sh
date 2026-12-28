#!/usr/bin/env bash
# Tests a rolling upgrade from an earlier release to this tree, as COMPATIBILITY.md describes it,
# with real binaries, the mock provider and PostgreSQL (LV_ADMIN_URL, by default the local
# development server):
#   1. the earlier release runs, with a team, a virtual key and a sealed provider credential;
#   2. this tree's migrations are applied while it serves, and it keeps serving: its key, its
#      stored model and its management API all still work;
#   3. this tree starts beside it on the same database, and both answer the same keys, including
#      one made by the new instance;
#   4. the earlier release stops, and nothing it stored is lost.
# Usage: scripts/upgrade-test.sh [FROM]   (FROM: a tag or commit; the newest tag by default)
# The earlier release is built from `git archive` in its own directory, once per commit.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
FROM="${1:-$(git -C "$ROOT" describe --tags --abbrev=0 2>/dev/null || echo 58cfff7)}"
FROM_COMMIT=$(git -C "$ROOT" rev-parse --short "$FROM^{commit}")
OLD_TREE="${LV_UPGRADE_DIR:-${TMPDIR:-/tmp}/llmvega-upgrade}/$FROM_COMMIT"
ADMIN="${LV_ADMIN_URL:-postgres://postgres@127.0.0.1:6432/postgres}"
MOCK_PORT="${MOCK_PORT:-19997}"
OLD_PORT="${OLD_PORT:-14002}"
NEW_PORT="${NEW_PORT:-14003}"
# Random, as production refuses keys that look like examples (and the older release may not know
# `server.environment` to be told otherwise).
MASTER="sk-$(openssl rand -hex 24)"
PEPPER="$(openssl rand -hex 24)"
SEAL="$(openssl rand -hex 32)"
ROLE="lv_up_$$"
DB="lv_up_$$"
WORK="$(mktemp -d)"
base=${ADMIN%/*}
host_part=${base#*@}

cleanup() {
  kill ${MOCK_PID:-} ${OLD_PID:-} ${NEW_PID:-} 2>/dev/null || true
  wait 2>/dev/null || true
  psql -q "$ADMIN" -c "DROP DATABASE IF EXISTS $DB WITH (FORCE)" -c "DROP ROLE IF EXISTS $ROLE" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT
fail() {
  echo "FAIL: $*" >&2
  for log in old new; do echo "--- $log gateway log ---" >&2; tail -40 "$WORK/$log.log" >&2 2>/dev/null || true; done
  exit 1
}

echo "building $FROM ($FROM_COMMIT) and this tree"
if [ ! -x "$OLD_TREE/target/release/llmvega" ]; then
  mkdir -p "$OLD_TREE"
  git -C "$ROOT" archive "$FROM_COMMIT" | tar -x -C "$OLD_TREE"
  CARGO_TARGET_DIR="$OLD_TREE/target" cargo build --release -q -p lv-gateway --manifest-path "$OLD_TREE/Cargo.toml"
fi
cargo build --release -q -p lv-gateway -p lv-mock-provider --manifest-path "$ROOT/Cargo.toml"
OLD="$OLD_TREE/target/release/llmvega"
NEW="$TARGET_DIR/release/llmvega"
old_migrations=$(ls "$OLD_TREE/crates/lv-store/migrations" | wc -l | tr -d ' ')
new_migrations=$(ls "$ROOT/crates/lv-store/migrations" | wc -l | tr -d ' ')

psql -q "$ADMIN" -c "CREATE ROLE $ROLE LOGIN NOSUPERUSER NOBYPASSRLS" -c "CREATE DATABASE $DB OWNER $ROLE"
psql -q "$base/$DB" -c "CREATE EXTENSION IF NOT EXISTS vector" >/dev/null

MOCK_PORT=$MOCK_PORT "$TARGET_DIR/release/lv-mock-provider" >"$WORK/mock.log" 2>&1 &
MOCK_PID=$!

# Settings both releases accept: an earlier release refuses those it does not know.
config() { # file, port
  cat >"$1" <<EOF
server: {host: 127.0.0.1, port: $2}
auth: {master_key: $MASTER, key_pepper: $PEPPER, key_cache_ttl_secs: 1}
database: {url: "postgres://$ROLE@$host_part/$DB", auto_migrate: false}
secrets: {active: k1, keys: {k1: $SEAL}}
model_groups:
  - name: file
    deployments: [{provider: openai, model: mock-file, api_base: "http://127.0.0.1:$MOCK_PORT/v1", api_key: mock-key}]
EOF
}
config "$WORK/old.yaml" $OLD_PORT
config "$WORK/new.yaml" $NEW_PORT

start() { # binary, config, log; sets STARTED
  LV_LOG=warn "$1" serve --config "$2" >"$3" 2>&1 &
  STARTED=$!
  local port
  port=$(grep -o 'port: [0-9]*' "$2" | cut -d' ' -f2)
  for _ in $(seq 1 100); do
    curl -sf "http://127.0.0.1:$port/readyz" >/dev/null && return 0
    kill -0 $STARTED 2>/dev/null || return 1
    sleep 0.1
  done
  return 1
}
admin() { # port method path [body]
  curl -s -X "$2" "http://127.0.0.1:$1$3" -H "authorization: Bearer $MASTER" \
    -H 'content-type: application/json' ${4:+-d "$4"}
}
field() { python3 -c "import json,sys; print(json.load(sys.stdin)$1)"; }
chat() { # port key; answers the HTTP status
  curl -s -o "$WORK/answer.json" -w '%{http_code}' "http://127.0.0.1:$1/v1/chat/completions" \
    -H "authorization: Bearer $2" -H 'content-type: application/json' \
    -d '{"model": "stored", "messages": [{"role": "user", "content": "still here?"}]}'
}
both_answer() { # what, key
  [ "$(chat $OLD_PORT "$2")" = 200 ] || fail "$FROM stopped answering $1: $(cat "$WORK/answer.json")"
  [ "$(chat $NEW_PORT "$2")" = 200 ] || fail "this tree does not answer $1: $(cat "$WORK/answer.json")"
}

echo "1. $FROM serving, with $old_migrations migrations"
"$OLD" migrate --config "$WORK/old.yaml" >/dev/null
start "$OLD" "$WORK/old.yaml" "$WORK/old.log" || fail "$FROM did not start"
OLD_PID=$STARTED
TEAM=$(admin $OLD_PORT POST /admin/v1/teams '{"name": "before"}' | field '["id"]')
admin $OLD_PORT POST /admin/v1/credentials '{"name": "mock", "provider": "openai", "api_key": "mock-key"}' >/dev/null
admin $OLD_PORT POST /admin/v1/stored_models "{\"model_group\": \"stored\", \"provider\": \"openai\", \"model\": \"mock-stored\", \"api_base\": \"http://127.0.0.1:$MOCK_PORT/v1\", \"credential\": \"mock\"}" >/dev/null
OLD_KEY=$(admin $OLD_PORT POST /admin/v1/keys "{\"team_id\": \"$TEAM\", \"name\": \"before\"}" | field '["key"]')
[ "$(chat $OLD_PORT "$OLD_KEY")" = 200 ] || fail "$FROM did not answer before the upgrade: $(cat "$WORK/answer.json")"

echo "2. this tree's migrations ($new_migrations) applied while $FROM serves"
"$NEW" migrate --config "$WORK/new.yaml" >/dev/null
applied=$(psql -Atq "$base/$DB" -c "SELECT count(*) FROM _sqlx_migrations WHERE success")
[ "$applied" = "$new_migrations" ] || fail "$applied migrations applied, expected $new_migrations"
sleep 1.5 # past the key cache, so the old instance reads the upgraded tables
[ "$(chat $OLD_PORT "$OLD_KEY")" = 200 ] || fail "$FROM stopped answering after the migrations: $(cat "$WORK/answer.json")"
[ "$(admin $OLD_PORT GET /admin/v1/teams | field "['data'][0]['name']")" = before ] || fail "$FROM cannot list teams"
admin $OLD_PORT POST /admin/v1/teams '{"name": "during"}' | field '["id"]' >/dev/null || fail "$FROM cannot add a team"

echo "3. this tree beside it on the same database"
start "$NEW" "$WORK/new.yaml" "$WORK/new.log" || fail "this tree did not start beside $FROM"
NEW_PID=$STARTED
both_answer "the key made before the upgrade" "$OLD_KEY"
NEW_KEY=$(admin $NEW_PORT POST /admin/v1/keys "{\"team_id\": \"$TEAM\", \"name\": \"after\"}" | field '["key"]')
both_answer "a key made by the new instance" "$NEW_KEY"

echo "4. $FROM stopped; nothing lost"
kill $OLD_PID; wait $OLD_PID 2>/dev/null || true; OLD_PID=
teams=$(admin $NEW_PORT GET /admin/v1/teams | python3 -c "import json,sys; print(sorted(t['name'] for t in json.load(sys.stdin)['data']))")
[ "$teams" = "['before', 'during']" ] || fail "teams after the upgrade: $teams"
[ "$(chat $NEW_PORT "$OLD_KEY")" = 200 ] || fail "the old key stopped working: $(cat "$WORK/answer.json")"
[ "$(admin $NEW_PORT GET /admin/v1/credentials | field "['data'][0]['name']")" = mock ] || fail "the credential was lost"

echo "upgrade from $FROM: OK"
