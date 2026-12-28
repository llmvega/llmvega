# Contributing to LLMVega

Thank you for helping. This page covers building, testing and what a change needs before it is merged.

## Building

You need Rust (the version in `Cargo.toml`'s `rust-version` or newer), Node.js 20 or newer for the
dashboard, Python 3.10 or newer with `uv` for the SDK and contract tests, PostgreSQL 15 or newer with
pgvector, and Valkey or Redis 7.

```sh
cargo build --workspace
cd dashboard && npm ci
```

## Testing

```sh
make lint                              # rustfmt and clippy with warnings as errors
make test                              # Rust tests that need no services
make pg-up redis-up test-db            # every Rust test, with PostgreSQL and Redis
make contract                          # the official OpenAI, Anthropic and Google SDKs against the binary
make sdk-test                          # the Python SDK
make dashboard-check                   # dashboard: API types current, lint, types, unit tests, build
make dashboard-e2e                     # dashboard Playwright workflows against a real gateway
cargo deny check                       # dependency licences and security advisories
```

Tests that need PostgreSQL or Redis read `LV_TEST_DATABASE_URL` (a superuser URL) and
`LV_TEST_REDIS_URL`; without them those tests pass without running, so set both before relying on a
green run.

## What a change needs

- Tests for the behaviour it adds or changes, at the level the behaviour lives: a unit test for a
  function, a gateway test (`crates/lv-gateway/tests`) for an endpoint, a Playwright workflow for a
  dashboard screen.
- `make lint` clean and every suite above passing.
- `FEATURES.md` updated when what LLMVega does changes.
- A design change recorded in `ARCHITECTURE.md`, as a decision record when it is a choice others
  could reasonably have made differently.
- Management API changes made in the handlers, with `make openapi-check` and `make dashboard-api` run
  so the OpenAPI document, the dashboard's client and the CLI follow.
- No secrets in code, tests, logs or error messages.

## Reporting bugs and asking for features

Open an issue with the template that fits. Report security problems privately, as
[SECURITY.md](SECURITY.md) describes, never in a public issue.

## Releasing

For maintainers. A release is one pushed tag; `.github/workflows/release.yml` does the rest.

1. Set the version in `Cargo.toml` (`workspace.package.version`), `deploy/helm/llmvega/Chart.yaml`
   (`version` and `appVersion`) and `sdk/python/llmvega/__init__.py`, and date its section in
   `CHANGELOG.md` (`## 0.2.0 — 2027-01-31`).
2. `scripts/release-check.sh 0.2.0` says it is ready; commit that on `main` with the full suite green.
3. `git tag v0.2.0 && git push origin v0.2.0`.

The workflow builds the binaries, images, chart and Python package, signs them, and publishes the
GitHub release only when every piece has built; the Python package goes to PyPI last.

## Licence

By contributing you agree that your contribution is licensed under the Apache License 2.0, as the
rest of LLMVega is.
