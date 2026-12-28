# Local development files (database, scratch files, live provider keys) live in LV_DEV, outside
# Git; point it elsewhere to keep them on another disk. CI points LV_TMP at its own directory.
LV_DEV ?= $(CURDIR)/.dev
LV_TMP ?= $(LV_DEV)/tmp
.PHONY: deploy-check backup-test upgrade-test helm-test build test lint fmt openapi-check upstream-check deny dashboard-api dashboard-check dashboard-e2e contract sdk-test examples guide bench live live-gateway redis-up redis-down test-redis pg-up pg-down test-db backends-up backends-down test-all check-config run-mock run

build:
	cargo build --workspace

test:
	cargo test --workspace

lint:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets -- -D warnings

fmt:
	cargo fmt --all

dashboard-api:       ## regenerate the dashboard's typed API client from the OpenAPI document
	scripts/dashboard-api.sh

dashboard-check:     ## dashboard: API types current, lint, types, unit tests, production build
	scripts/dashboard-api.sh --check
	cd dashboard && npm run -s lint && npm run -s typecheck && npm run -s test && NEXT_TELEMETRY_DISABLED=1 npx next build >/dev/null

dashboard-e2e:       ## dashboard Playwright workflows against a real gateway, database and mock (needs pg-up)
	LV_TEST_DATABASE_URL=$${LV_TEST_DATABASE_URL:-postgres://postgres@127.0.0.1:6432/llmvega_test} scripts/dashboard-e2e.sh

contract:            ## official OpenAI SDK against real gateway + mock binaries
	scripts/contract-test.sh

sdk-test:            ## the Python SDK: unit tests, then against real gateway + mock binaries
	LV_TEST_DATABASE_URL=postgres://postgres@127.0.0.1:6432/llmvega_test scripts/sdk-test.sh

examples:            ## every example against a real gateway + mock
	LV_TEST_DATABASE_URL=postgres://postgres@127.0.0.1:6432/llmvega_test scripts/examples-test.sh
guide:               ## guide/getting-started.md, step by step, against a mock
	LV_TEST_DATABASE_URL=postgres://postgres@127.0.0.1:6432/llmvega_test scripts/guide-test.sh

bench:               ## gateway-added latency vs direct upstream
	scripts/bench-overhead.sh

live:                ## real provider APIs; fill in $(LV_DEV)/live.env (see scripts/live.env.example)
	set -a; [ -f $(LV_DEV)/live.env ] && . $(LV_DEV)/live.env; set +a; \
	cargo test -p lv-providers --test live -- --nocapture --test-threads=1

live-gateway:        ## real gateway binary + official SDKs against the providers in live.env
	scripts/live-gateway.sh

redis-up:            ## local Valkey on :6390 for the Redis-backed tests (brew install valkey)
	valkey-server --port 6390 --bind 127.0.0.1 --save "" --appendonly no --dir $(LV_TMP) --daemonize yes --pidfile $(LV_TMP)/valkey.pid --logfile $(LV_TMP)/valkey.log

redis-down:
	valkey-cli -p 6390 shutdown nosave || true

test-redis:          ## all tests, including the Redis backend and multi-instance tests
	LV_TEST_REDIS_URL=redis://127.0.0.1:6390 cargo test --workspace

pg-up:               ## local PostgreSQL 17 on :6432 (binaries in the dev image)
	pg_ctl -D $(LV_DEV)/pgdata -o "-p 6432 -k $(LV_TMP) -c listen_addresses=127.0.0.1" -l $(LV_TMP)/pg.log -w start

pg-down:
	pg_ctl -D $(LV_DEV)/pgdata -m fast stop || true

test-db:             ## all tests with PostgreSQL and Redis available
	LV_TEST_DATABASE_URL=postgres://postgres@127.0.0.1:6432/llmvega_test LV_TEST_REDIS_URL=redis://127.0.0.1:6390 cargo test --workspace; status=$$?; $(MAKE) -s test-db-clean; exit $$status

backends-up:         ## Sentinel, cluster and TLS Valkey, and Azurite, for the cache backend tests
	scripts/redis-topologies.sh up > $(LV_TMP)/backends.env
	scripts/object-stores.sh up >> $(LV_TMP)/backends.env

backends-down:
	scripts/redis-topologies.sh down
	scripts/object-stores.sh down
	rm -f $(LV_TMP)/backends.env

test-all:            ## test-db, and the cache backend tests against what backends-up started
	. $(LV_TMP)/backends.env && $(MAKE) test-db

test-db-clean:       ## drop the throwaway databases the tests create
	psql -h 127.0.0.1 -p 6432 -U postgres -d postgres -Atc "SELECT format('DROP DATABASE %I WITH (FORCE);', datname) FROM pg_database WHERE datname LIKE 'lv\\_t\\_%'" | psql -q -h 127.0.0.1 -p 6432 -U postgres -d postgres

openapi-check:       ## validate the management API's OpenAPI document (needs uv)
	cargo run -q -p lv-gateway -- openapi > $(LV_TMP)/openapi.json
	uv run -q --no-project --with openapi-spec-validator python -m openapi_spec_validator $(LV_TMP)/openapi.json

upstream-check:      ## no other gateway's name outside NOTICE and the pricing catalog's source record
	scripts/upstream-check.sh

deny:                ## dependency licences, security advisories and banned crates (cargo install cargo-deny)
	cargo deny check

deploy-check:        ## the Helm chart (lint, rendering) and Terraform modules (format, validate, tests on mocked providers)
	scripts/deploy-check.sh

backup-test:         ## back up a serving instance and restore it elsewhere (local PostgreSQL)
	scripts/backup-restore-test.sh

upgrade-test:        ## a rolling upgrade from an earlier release (FROM=tag or commit; the newest tag by default)
	LV_UPGRADE_DIR=$(LV_TMP)/upgrade scripts/upgrade-test.sh $(FROM)

helm-test:           ## install, test and upgrade the chart on a throwaway kind cluster (needs kind and Docker)
	scripts/helm-test.sh

check-config:
	cargo run -q -p lv-gateway -- check --config config/llmvega.example.yaml

run-mock:
	cargo run -q -p lv-mock-provider

run:
	cargo run -q -p lv-gateway -- serve --config $${LV_CONFIG:-llmvega.yaml}
