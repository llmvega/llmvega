  psql "$ADMIN_URL" -qc "DROP DATABASE IF EXISTS ${DB}_behind WITH (FORCE)" >/dev/null 2>&1 || true
#!/usr/bin/env bash
# Runs guide/getting-started.md step by step against the mock provider and a real database. Each
# command run here must appear on the page word for word, so the page cannot drift from what works.
# The page's configurations are used as they are, with only the providers' addresses pointed at the
# mock (and, to make OpenAI fail, a mock directive added to its model's name).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PAGE="$ROOT/guide/getting-started.md"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
MOCK_PORT="${MOCK_PORT:-19994}"
: "${LV_TEST_DATABASE_URL:?set LV_TEST_DATABASE_URL, such as postgres://postgres@127.0.0.1:6432/llmvega_test}"
DB="lv_t_guide_$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"
ADMIN_URL="$LV_TEST_DATABASE_URL"
SERVER="${ADMIN_URL#*://}"; SERVER="${SERVER#*@}"; SERVER="${SERVER%%/*}"
APP_URL="postgres://lv_test_app:lv_test_app@$SERVER/$DB"
WORK="$(mktemp -d)"
cleanup() {
  kill ${MOCK_PID:-} ${GW_PID:-} ${BRIDGE_PID:-} 2>/dev/null || true
  wait 2>/dev/null || true
  psql "$ADMIN_URL" -qc "DROP DATABASE IF EXISTS $DB WITH (FORCE)" >/dev/null 2>&1 || true
  psql "$ADMIN_URL" -qc "DROP DATABASE IF EXISTS ${DB}_behind WITH (FORCE)" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT
fail() { echo "guide: $*" >&2; echo "--- gateway log ---" >&2; tail -40 "$WORK/gateway.log" >&2 2>/dev/null || true; exit 1; }
# on_page <text>: the page shows this command or text.
on_page() { grep -qF -- "$1" "$PAGE" || fail "guide/getting-started.md no longer says: $1"; }
# the_yaml: the page's full configuration, the block that starts with `# llmvega.yaml`.
the_yaml() { awk '/^```yaml$/{getline; if ($0 == "# llmvega.yaml") {on=1}} on && /^```$/{exit} on' "$PAGE"; }

psql "$ADMIN_URL" -qc "DO \$\$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'lv_test_app') THEN CREATE ROLE lv_test_app LOGIN PASSWORD 'lv_test_app' NOSUPERUSER NOBYPASSRLS; END IF; END \$\$"
psql "$ADMIN_URL" -qc "CREATE DATABASE $DB OWNER lv_test_app"

on_page "cargo build --release -p lv-gateway"
cargo build --release -q -p lv-gateway -p lv-mock-provider --manifest-path "$ROOT/Cargo.toml"
export PATH="$TARGET_DIR/release:$PATH"
MOCK_PORT=$MOCK_PORT "$TARGET_DIR/release/lv-mock-provider" >"$WORK/mock.log" 2>&1 &
MOCK_PID=$!
MOCK="http://127.0.0.1:$MOCK_PORT"
cd "$WORK"

echo "guide: 3. secrets and a configuration"
on_page "llmvega setup init"
llmvega setup init >/dev/null
[ "$(stat -f %Lp llmvega.env 2>/dev/null || stat -c %a llmvega.env)" = 600 ] || fail "llmvega.env is readable by others"
on_page "LV_DATABASE_URL=postgres://"
on_page "OPENAI_API_KEY=sk-..."
printf 'LV_DATABASE_URL=%s\nOPENAI_API_KEY=mock-key\n' "$APP_URL" >>llmvega.env
# The starter configuration, pointed at the mock.
MOCK="$MOCK" perl -pi -e 's|^(\s+)api_key: "\$\{env:OPENAI_API_KEY\}"\n|$&$1api_base: $ENV{MOCK}/v1\n|' llmvega.yaml
grep -q "api_base: $MOCK/v1" llmvega.yaml || fail "could not point the starter configuration at the mock"
on_page "set -a; . ./llmvega.env; set +a"
set -a; . ./llmvega.env; set +a
on_page "llmvega check"
llmvega check >/dev/null || fail "llmvega check refused the starter configuration"
on_page "llmvega migrate"
llmvega migrate >/dev/null

start() {
  LV_LOG=warn llmvega serve >"$WORK/gateway.log" 2>&1 &
  GW_PID=$!
  for _ in $(seq 1 100); do curl -sf localhost:4000/readyz >/dev/null && return; sleep 0.1; done
  fail "the gateway did not start"
}
echo "guide: 4. start it"
on_page "llmvega serve"
start
on_page "-d '{\"model\": \"gpt-4o-mini\", \"messages\": [{\"role\": \"user\", \"content\": \"Say hello\"}]}'"
curl -sf -D "$WORK/headers" localhost:4000/v1/chat/completions \
  -H "authorization: Bearer $LV_MASTER_KEY" -H 'content-type: application/json' \
  -d '{"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "Say hello"}]}' >"$WORK/out.json" || fail "the first request"
grep -q '"Echo: Say hello"' "$WORK/out.json" || fail "the first request's answer: $(cat "$WORK/out.json")"
for h in x-llmvega-model-group x-llmvega-deployment-id x-llmvega-attempts x-llmvega-call-id; do
  on_page "\`$h\`"
  grep -qi "^$h:" "$WORK/headers" || fail "no $h header"
done

echo "guide: 5. a key for your application"
on_page "export LLMVEGA_URL=http://localhost:4000 LLMVEGA_API_KEY=\"\$LV_MASTER_KEY\""
export LLMVEGA_URL=http://localhost:4000 LLMVEGA_API_KEY="$LV_MASTER_KEY"
on_page "llmvega keys create --name my-app --models gpt-4o-mini"
llmvega keys create --name my-app --models gpt-4o-mini >"$WORK/key.json" || fail "keys create"
KEY_ID="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["id"])' "$WORK/key.json")"
KEY="$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(d.get("key") or d["secret"])' "$WORK/key.json")"
PY="$(uv python find 3.13)"
# The page's Python, with the key just made.
awk '/^```python$/{on=1; next} on && /^```$/{exit} on' "$PAGE" | sed "s|api_key=\"sk-...\"|api_key=\"$KEY\"|" >"$WORK/app.py"
grep -q "$KEY" "$WORK/app.py" || fail "the page's Python no longer takes the key as api_key=\"sk-...\""
uv run --quiet --no-project --python "$PY" --with 'openai>=1.40' python "$WORK/app.py" >"$WORK/out.txt" 2>&1 || { cat "$WORK/out.txt" >&2; fail "the page's Python"; }
grep -qx "Echo: Say hello" "$WORK/out.txt" || fail "the page's Python printed: $(cat "$WORK/out.txt")"

echo "guide: 6. a second provider, and a fallback"
kill $GW_PID; wait $GW_PID 2>/dev/null || true
on_page "ANTHROPIC_API_KEY="
export ANTHROPIC_API_KEY=mock-key
# The page's configuration, with OpenAI made to fail and both providers pointed at the mock.
the_yaml | sed -e "s|{provider: openai, model: gpt-4o-mini,|{provider: openai, model: gpt-4o-mini-fail-503, api_base: \"$MOCK/v1\",|" \
  -e "s|{provider: anthropic,|{provider: anthropic, api_base: \"$MOCK\",|" >llmvega.yaml
grep -q "fail-503" llmvega.yaml && grep -q "api_base: \"$MOCK\"," llmvega.yaml || fail "could not point the page's configuration at the mock"
llmvega check >/dev/null || fail "llmvega check refused the page's configuration"
start
on_page "llmvega keys update <id> --models gpt-4o-mini,claude"
llmvega keys update "$KEY_ID" --models gpt-4o-mini,claude >/dev/null || fail "keys update"
curl -s -D "$WORK/headers" localhost:4000/v1/chat/completions \
  -H "authorization: Bearer $KEY" -H 'content-type: application/json' \
  -d '{"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "Say hello"}]}' >"$WORK/out.json"
grep -q '"Echo: Say hello"' "$WORK/out.json" || fail "the fallback's answer: $(cat "$WORK/out.json")"
grep -qi "^x-llmvega-fallbacks:" "$WORK/headers" || fail "no x-llmvega-fallbacks header"
grep -qi "^x-llmvega-model-group: claude" "$WORK/headers" || fail "the answer did not come from claude: $(cat "$WORK/headers")"
# Three tries on OpenAI (the first and two retries), then one on Claude.
grep -qi "^x-llmvega-attempts: 4" "$WORK/headers" || fail "the page says OpenAI is retried twice: $(grep -i attempts "$WORK/headers")"

echo "guide: concepts: a team, its key, a budget and a rate limit"
CONCEPTS="$ROOT/guide/concepts.md"
on_concepts() { grep -qF -- "$1" "$CONCEPTS" || fail "guide/concepts.md no longer says: $1"; }
id_of() { python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["id"])' "$1"; }
on_concepts "llmvega teams create --name search --models gpt-4o-mini,claude"
llmvega teams create --name search --models gpt-4o-mini,claude >"$WORK/team.json" || fail "teams create"
TEAM_ID="$(id_of "$WORK/team.json")"
on_concepts "llmvega keys create --name search-api --team-id <team id> --service-account"
llmvega keys create --name search-api --team-id "$TEAM_ID" --service-account >"$WORK/team-key.json" || fail "keys create in a team"
TEAM_KEY_ID="$(id_of "$WORK/team-key.json")"
TEAM_KEY="$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(d.get("key") or d["secret"])' "$WORK/team-key.json")"
on_concepts "llmvega budgets create --name search-monthly --max-budget 100 --soft-budget 80 --duration 1mo"
llmvega budgets create --name search-monthly --max-budget 100 --soft-budget 80 --duration 1mo >"$WORK/budget.json" || fail "budgets create"
on_concepts "llmvega budgets assignments create <budget id> --entity-type team --entity-id <team id>"
llmvega budgets assignments create "$(id_of "$WORK/budget.json")" --entity-type team --entity-id "$TEAM_ID" >/dev/null || fail "budgets assignments create"
on_concepts "llmvega rate-limits create --entity-type key --entity-id <key id> --rpm 60"
llmvega rate-limits create --entity-type key --entity-id "$TEAM_KEY_ID" --rpm 60 >/dev/null || fail "rate-limits create"
ask() { curl -s -o "$WORK/out.json" -D "$WORK/headers" -w '%{http_code}' localhost:4000/v1/chat/completions \
  -H "authorization: Bearer $1" -H 'content-type: application/json' \
  -d "{\"model\": \"$2\", \"messages\": [{\"role\": \"user\", \"content\": \"Say hello\"}]}"; }
# The team's list holds the key to its two models, whatever the key's own list says.
[ "$(ask "$TEAM_KEY" claude)" = 200 ] || fail "the team's key and claude: $(cat "$WORK/out.json")"
grep -qi "^x-llmvega-response-cost:" "$WORK/headers" || fail "no x-llmvega-response-cost header"
# 60 a minute: the key is refused well before its 70th request.
limited=""
for _ in $(seq 1 70); do
  code="$(ask "$TEAM_KEY" claude)"
  if [ "$code" = 429 ]; then limited=1; break; fi
  [ "$code" = 200 ] || fail "a request under the rate limit: $code $(cat "$WORK/out.json")"
done
[ -n "$limited" ] || fail "70 requests in a row were not rate limited at 60 a minute"
grep -q '"rate_limited"' "$WORK/out.json" || fail "the refusal: $(cat "$WORK/out.json")"
grep -qi "^retry-after:" "$WORK/headers" || fail "the refusal has no Retry-After"

echo "guide: every x-llmvega- header the guide names is one the gateway uses"
for h in $(grep -rhoE 'x-llmvega-[a-z0-9-]*[a-z0-9]' "$ROOT/guide" | sort -u); do
  grep -rqF "\"$h" "$ROOT/crates" || fail "the guide names $h, which the code does not"
done

echo "guide: migrating: the configuration, a team from a file, and the old keys through the bridge"
MIGRATING="$ROOT/guide/migrating.md"
on_migrating() { grep -qF -- "$1" "$MIGRATING" || fail "guide/migrating.md no longer says: $1"; }
cp "$ROOT/examples/migrate/other-gateway.yaml" old-config.yaml
on_migrating "llmvega import old-config.yaml -o models.yaml"
llmvega import old-config.yaml -o models.yaml >"$WORK/import.txt" 2>&1 || { cat "$WORK/import.txt" >&2; fail "import"; }
on_migrating "\`everything was converted\`"
grep -q "everything was converted" "$WORK/import.txt" || fail "import printed: $(cat "$WORK/import.txt")"
grep -q "^model_groups:" models.yaml && grep -q "^routing:" models.yaml || fail "import wrote no model_groups or routing"
on_migrating "llmvega teams create --data @team.json"
echo '{"name": "from-the-old-gateway", "models": ["claude"]}' >team.json
llmvega teams create --data @team.json >/dev/null || fail "teams create --data"
# The old key, its digest by the page's command, and a map to the key made in step 5.
OLD_KEY="sk-old-$(od -An -N12 -tx1 /dev/urandom | tr -d ' \n')"
DIGEST_CMD="python3 -c 'import hashlib, sys; print(hashlib.sha256(sys.argv[1].encode()).hexdigest())'"
on_migrating "$DIGEST_CMD <old key>"
DIGEST="$(python3 -c 'import hashlib, sys; print(hashlib.sha256(sys.argv[1].encode()).hexdigest())' "$OLD_KEY")"
printf '{"%s": "%s"}\n' "$DIGEST" "$KEY_ID" >key-map.json
on_migrating 'echo "KEY_BRIDGE_SECRET=$(openssl rand -hex 32)" >>llmvega.env'
echo "KEY_BRIDGE_SECRET=$(openssl rand -hex 32)" >>llmvega.env
on_migrating "set -a; . ./llmvega.env; set +a"
set -a; . ./llmvega.env; set +a
on_migrating "KEY_MAP=key-map.json python3 examples/key_bridge.py"
KEY_MAP=key-map.json python3 "$ROOT/examples/key_bridge.py" >"$WORK/bridge.log" 2>&1 &
BRIDGE_PID=$!
for _ in $(seq 1 50); do curl -s -o /dev/null http://127.0.0.1:8703/ && break; sleep 0.1; done
kill $GW_PID; wait $GW_PID 2>/dev/null || true
awk '/^```yaml$/{getline; if ($0 == "plugins:") {on=1}} on && /^```$/{exit} on' "$MIGRATING" >"$WORK/plugins.yaml"
grep -q "hooks: \[auth\]" "$WORK/plugins.yaml" || fail "guide/migrating.md has no plugins block"
cat "$WORK/plugins.yaml" >>llmvega.yaml
llmvega check >/dev/null || fail "llmvega check refused the configuration with the bridge"
start
[ "$(ask "$OLD_KEY" claude)" = 200 ] || fail "an old key through the bridge: $(cat "$WORK/out.json")"
[ "$(ask "sk-old-unknown" claude)" = 401 ] || fail "an unknown old key was not refused: $(cat "$WORK/out.json")"
kill $BRIDGE_PID; wait $BRIDGE_PID 2>/dev/null || true
echo "guide: deployment: migrations, the database's settings, health checks and draining"
DEPLOY="$ROOT/guide/deployment.md"
on_deployment() { grep -qF -- "$1" "$DEPLOY" || fail "guide/deployment.md no longer says: $1"; }
# What the page copies from the compose stack and the chart is what they say.
for line in "cp prod.env.example prod.env" \
  "docker compose -f docker-compose.prod.yml --env-file prod.env up -d" \
  "docker compose -f docker-compose.prod.yml --env-file prod.env exec gateway llmvega setup owner --email you@example.com"; do
  on_deployment "$line"
  grep -qF -- "$line" "$ROOT/deploy/compose/docker-compose.prod.yml" || fail "the compose stack no longer says: $line"
done
for line in "kubectl create namespace llmvega" \
  "kubectl -n llmvega create secret generic llmvega --from-env-file=prod.env" \
  "helm install llmvega deploy/helm/llmvega -n llmvega -f my-values.yaml" \
  "helm test llmvega -n llmvega"; do
  on_deployment "$line"
  grep -qF -- "$line" "$ROOT/deploy/helm/llmvega/README.md" || fail "the chart's README no longer says: $line"
done
on_deployment "llmvega migrate"
llmvega migrate >"$WORK/migrate.txt" 2>&1 || { cat "$WORK/migrate.txt" >&2; fail "llmvega migrate"; }
# The page's database settings are checked by crates/lv-config/tests/reference.rs, without a database.
[ "$(curl -s -o /dev/null -w '%{http_code}' localhost:4000/healthz)" = 200 ] || fail "/healthz"
curl -s "localhost:4000/readyz?verbose" | grep -q '"database":"up"' || fail "/readyz?verbose: $(curl -s 'localhost:4000/readyz?verbose')"
on_deployment "llmvega instances drain <instance id>"
on_deployment "llmvega instances resume <instance id>"
llmvega instances >"$WORK/instances.json" || fail "llmvega instances"
INSTANCE="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["data"][0]["id"])' "$WORK/instances.json")"
llmvega instances drain "$INSTANCE" >/dev/null || fail "llmvega instances drain"
[ "$(curl -s -o /dev/null -w '%{http_code}' localhost:4000/readyz)" = 503 ] || fail "a drained instance said it was ready"
[ "$(ask "$KEY" claude)" = 200 ] || fail "a drained instance did not answer what reached it"
llmvega instances resume "$INSTANCE" >/dev/null || fail "llmvega instances resume"
[ "$(curl -s -o /dev/null -w '%{http_code}' localhost:4000/readyz)" = 200 ] || fail "a resumed instance was not ready"
echo "guide: troubleshooting and the command line"
TROUBLE="$ROOT/guide/troubleshooting.md"
on_trouble() { grep -qF -- "$1" "$TROUBLE" || fail "guide/troubleshooting.md no longer says: $1"; }
CLI="$ROOT/guide/sdk-and-cli.md"
on_cli() { grep -qF -- "$1" "$CLI" || fail "guide/sdk-and-cli.md no longer says: $1"; }
# A call's id finds it in the request log, once it has been written out.
[ "$(ask "$KEY" claude)" = 200 ] || fail "a call for the request log"
CALL="$(awk -F': ' 'tolower($1)=="x-llmvega-call-id"{print $2}' "$WORK/headers" | tr -d '\r')"
on_trouble "llmvega requests get <call id>"
sleep 1
llmvega requests get "$CALL" >"$WORK/request.json" 2>&1 || fail "llmvega requests get: $(cat "$WORK/request.json")"
grep -qF "$CALL" "$WORK/request.json" || fail "the request log has no $CALL: $(cat "$WORK/request.json")"
for line in "llmvega deployments health list" "llmvega deployments health check" "llmvega errors list"; do
  on_trouble "$line"
  $line >"$WORK/out.txt" 2>&1 || fail "$line: $(cat "$WORK/out.txt")"
done
on_trouble "llmvega debug transform --request"
llmvega debug transform --request '{"model": "claude", "messages": [{"role": "user", "content": "hi"}]}' >"$WORK/out.txt" 2>&1 \
  || fail "llmvega debug transform: $(cat "$WORK/out.txt")"
# `llmvega check` reports a database a release behind, and leaves it as it was.
on_trouble "llmvega check -c llmvega.yaml"
BEHIND="${DB}_behind"
psql "$ADMIN_URL" -qc "CREATE DATABASE $BEHIND OWNER lv_test_app"
BEHIND_URL="postgres://lv_test_app:lv_test_app@$SERVER/$BEHIND"
LV_DATABASE_URL="$BEHIND_URL" llmvega check -c llmvega.yaml >"$WORK/check.txt" 2>&1 || fail "llmvega check on an empty database: $(cat "$WORK/check.txt")"
grep -q "needs [0-9]* migrations" "$WORK/check.txt" || fail "llmvega check did not report the migrations: $(cat "$WORK/check.txt")"
[ "$(psql "$BEHIND_URL" -tAc "SELECT to_regclass('_sqlx_migrations') IS NULL")" = t ] || fail "llmvega check migrated the database"
psql "$ADMIN_URL" -qc "DROP DATABASE $BEHIND WITH (FORCE)"
for line in "llmvega commands" "llmvega keys create --help" "llmvega keys list --all"; do
  on_cli "$line"
  $line >"$WORK/out.txt" 2>&1 || fail "$line: $(cat "$WORK/out.txt")"
done
on_cli "llmvega usage query --from 2026-12-01 --to 2026-12-31"
llmvega usage query --from 2026-12-01 --to 2026-12-31 >"$WORK/out.txt" 2>&1 || fail "llmvega usage query: $(cat "$WORK/out.txt")"
on_cli "llmvega keys create --name ci --models gpt,claude --expires-in 30d"
echo "guide: the dashboard page names every page in the dashboard's menu"
grep -o 'label: "[^"]*"' "$ROOT/dashboard/src/components/shell/nav.ts" | sed 's/label: "//; s/"$//' | while read -r label; do
  [ "$label" = Overview ] && continue
  grep -qF -- "**$label**" "$ROOT/guide/dashboard.md" || fail "guide/dashboard.md does not name the dashboard's $label page"
done
[ -f "$ROOT/CHANGELOG.md" ] || fail "no CHANGELOG.md"
echo "guide: 7. an owner for the dashboard"
on_page "llmvega setup owner --email you@example.com"
llmvega setup owner --email you@example.com >"$WORK/owner.txt" 2>&1 || { cat "$WORK/owner.txt" >&2; fail "setup owner"; }
grep -q "accept-invitation?token=" "$WORK/owner.txt" || fail "setup owner printed no link: $(cat "$WORK/owner.txt")"

echo "guide: OK"
