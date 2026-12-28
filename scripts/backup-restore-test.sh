#!/usr/bin/env bash
# Tests the backup and restore procedure end to end, with the release binary, the mock provider and
# a PostgreSQL server where it may create roles and databases (LV_ADMIN_URL, by default the local
# development server). The gateway connects as an ordinary role, as in production:
#   1. an instance stores a team, a virtual key and a sealed provider credential, and answers a
#      call through a model that uses that credential;
#   2. it is backed up while serving by a read-only role exempt from row-level security
#      (scripts/backup.sh; the gateway's own role is refused), and restored by an administrator into
#      a new, empty database (scripts/restore.sh), the gateway's role owning it again;
#   3. a gateway on the restored database answers the same key, through the same credential;
#   4. without the original `secrets.keys` the credential cannot be opened, and without the
#      original `auth.key_pepper` the key is not recognised: they must be backed up too.
# Usage: scripts/backup-restore-test.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
ADMIN="${LV_ADMIN_URL:-postgres://postgres@127.0.0.1:6432/postgres}"
MOCK_PORT="${MOCK_PORT:-19998}"
GW_PORT="${GW_PORT:-14001}"
MASTER="sk-backup-master-0123456789abcdef"
PEPPER="backup-test-pepper-0123456789abcdef0123"
SEAL="backup-test-secrets-key-0123456789abcdef0123456789"
ROLE="lv_bk_$$"
BACKUP_ROLE="lv_bkr_$$"
SRC="lv_bk_src_$$"
DST="lv_bk_dst_$$"
WORK="$(mktemp -d)"
base=${ADMIN%/*}
host_part=${base#*@}

cleanup() {
  kill ${MOCK_PID:-} ${GW_PID:-} 2>/dev/null || true
  wait 2>/dev/null || true
  psql -q "$ADMIN" -c "DROP DATABASE IF EXISTS $SRC WITH (FORCE)" -c "DROP DATABASE IF EXISTS $DST WITH (FORCE)" \
    -c "DROP ROLE IF EXISTS $ROLE" -c "DROP ROLE IF EXISTS $BACKUP_ROLE" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT
fail() { echo "FAIL: $*" >&2; echo "--- gateway log ---" >&2; cat "$WORK/gateway.log" >&2 2>/dev/null || true; exit 1; }

cargo build --release -q -p lv-gateway -p lv-mock-provider --manifest-path "$ROOT/Cargo.toml"
LV="$TARGET_DIR/release/llmvega"

# The gateway's own role: not a superuser and not exempt from row-level security.
psql -q "$ADMIN" -c "CREATE ROLE $ROLE LOGIN NOSUPERUSER NOBYPASSRLS" \
  -c "CREATE ROLE $BACKUP_ROLE LOGIN NOSUPERUSER BYPASSRLS" -c "GRANT pg_read_all_data TO $BACKUP_ROLE" \
  -c "CREATE DATABASE $SRC OWNER $ROLE" -c "CREATE DATABASE $DST OWNER $ROLE"
for db in $SRC $DST; do
  psql -q "$base/$db" -c "CREATE EXTENSION IF NOT EXISTS vector" >/dev/null
done
url_of() { echo "postgres://${2:-$ROLE}@$host_part/$1"; }

MOCK_PORT=$MOCK_PORT "$TARGET_DIR/release/lv-mock-provider" >"$WORK/mock.log" 2>&1 &
MOCK_PID=$!

config() { # database, secrets key, pepper
  cat >"$WORK/llmvega.yaml" <<EOF
server: {host: 127.0.0.1, port: $GW_PORT, environment: development}
auth: {master_key: $MASTER, key_pepper: $3, key_cache_ttl_secs: 1}
database: {url: "$(url_of "$1")", auto_migrate: false}
secrets: {active: k1, keys: {k1: $2}}
model_groups:
  - name: file
    deployments: [{provider: openai, model: mock-file, api_base: "http://127.0.0.1:$MOCK_PORT/v1", api_key: mock-key}]
EOF
}

start() {
  LV_LOG=warn "$LV" serve --config "$WORK/llmvega.yaml" >"$WORK/gateway.log" 2>&1 &
  GW_PID=$!
  for _ in $(seq 1 100); do
    curl -sf "http://127.0.0.1:$GW_PORT/readyz" >/dev/null && return 0
    kill -0 $GW_PID 2>/dev/null || return 1
    sleep 0.1
  done
  return 1
}
stop() { kill $GW_PID; wait $GW_PID 2>/dev/null || true; GW_PID=; }

admin() { # method path [body]
  curl -s -X "$1" "http://127.0.0.1:$GW_PORT$2" -H "authorization: Bearer $MASTER" \
    -H 'content-type: application/json' ${3:+-d "$3"}
}
field() { python3 -c "import json,sys; print(json.load(sys.stdin)$1)"; }
# Answers the HTTP status of a chat call with $KEY to the stored model, and keeps the answer.
chat() {
  curl -s -o "$WORK/answer.json" -w '%{http_code}' "http://127.0.0.1:$GW_PORT/v1/chat/completions" \
    -H "authorization: Bearer $KEY" -H 'content-type: application/json' \
    -d '{"model": "stored", "messages": [{"role": "user", "content": "kept?"}]}'
}

echo "1. an instance with a team, a key and a sealed credential"
config $SRC "$SEAL" "$PEPPER"
"$LV" migrate --config "$WORK/llmvega.yaml" >/dev/null
start || fail "the gateway did not start"
TEAM=$(admin POST /admin/v1/teams '{"name": "kept"}' | field '["id"]')
admin POST /admin/v1/credentials '{"name": "mock", "provider": "openai", "api_key": "mock-key"}' >/dev/null
admin POST /admin/v1/stored_models "{\"model_group\": \"stored\", \"provider\": \"openai\", \"model\": \"mock-stored\", \"api_base\": \"http://127.0.0.1:$MOCK_PORT/v1\", \"credential\": \"mock\"}" >/dev/null
KEY=$(admin POST /admin/v1/keys "{\"team_id\": \"$TEAM\", \"name\": \"kept\"}" | field '["key"]')
[ "$(chat)" = 200 ] || fail "the stored model did not answer before the backup: $(cat "$WORK/answer.json")"

echo "2. backed up while serving, restored into an empty database"
if "$ROOT/scripts/backup.sh" "$(url_of $SRC)" "$WORK/refused.dump" 2>"$WORK/refused.txt"; then
  fail "the gateway's own role made a backup, missing what row-level security hid from it"
fi
grep -q "bound by row-level security" "$WORK/refused.txt" || fail "unexpected refusal: $(cat "$WORK/refused.txt")"
"$ROOT/scripts/backup.sh" "$(url_of $SRC $BACKUP_ROLE)" "$WORK/llmvega.dump"
[ "$(chat)" = 200 ] || fail "the gateway stopped answering during the backup"
stop
if "$ROOT/scripts/restore.sh" "$WORK/llmvega.dump" "$base/$SRC" 2>"$WORK/refused.txt"; then
  fail "restore.sh wrote over a database that has tables"
fi
grep -q "restore into an empty one" "$WORK/refused.txt" || fail "unexpected refusal: $(cat "$WORK/refused.txt")"
"$ROOT/scripts/restore.sh" "$WORK/llmvega.dump" "$base/$DST"

echo "3. the restored instance answers the same key through the same credential"
config $DST "$SEAL" "$PEPPER"
start || fail "the gateway did not start on the restored database"
[ "$(chat)" = 200 ] || fail "the restored instance did not answer: $(cat "$WORK/answer.json")"
grep -q "kept?" "$WORK/answer.json" || fail "unexpected answer: $(cat "$WORK/answer.json")"
[ "$(admin GET /admin/v1/teams | python3 -c "import json,sys; print(sum(t['name'] == 'kept' for t in json.load(sys.stdin)['data']))")" = 1 ] \
  || fail "the team was not restored"
owner=$(psql -Atq "$base/$DST" -c "SELECT tableowner FROM pg_tables WHERE tablename = 'api_keys'")
[ "$owner" = "$ROLE" ] || fail "restored tables belong to $owner, not the gateway's role"
stop

echo "4. the keys outside the database are needed too"
config $DST "another-secrets-key-0123456789abcdef0123456789" "$PEPPER"
if start; then
  [ "$(chat)" != 200 ] || fail "the credential opened without its secrets key"
  stop
fi
config $DST "$SEAL" "another-pepper-0123456789abcdef01234567"
start || fail "the gateway did not start with another pepper"
[ "$(chat)" = 401 ] || fail "the key was accepted under another pepper"
stop

echo "backup and restore: OK"
