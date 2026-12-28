# LLMVega — Architecture

LLMVega is a production-grade LLM gateway, SDK and admin platform. [FEATURES.md](FEATURES.md) lists what it does. This document records the design decisions. Each one has a short rationale, so it can be challenged later.

---

## 1. Goals and non-goals

**Goals, in priority order:**
1. Correctness of accounting and enforcement. Spend, budgets and rate limits must be exact, idempotent, and consistent across many instances.
2. Low added latency. The gateway should add at most about 3 ms at p50 and 10 ms at p99, excluding upstream time, with an auth-cache hit and no guardrails.
3. Horizontal scalability: stateless data-plane pods, with shared state in Redis and Postgres.
4. Security by default: hashed keys, encrypted credentials, tenant isolation in three layers, and redacted logs.
5. Extensibility without forking. New OpenAI-compatible providers are added as config. New native providers, guardrails, exporters and routing strategies are added by implementing a trait. Custom user logic runs as WASM plugins or HTTP webhooks.
6. Standard wire formats on the data plane, our own design everywhere else. Inference endpoints speak the OpenAI, Anthropic and Gemini wire formats, so existing client SDKs work unchanged. The management API, config schema, roles model and SDK interface are designed from first principles (§6, §6a, ADRs in §14). A one-shot `llmvega import` command migrates configs from other gateways. It is a migration tool, not a runtime compatibility layer.

**Non-goals:**
- Running arbitrary Python inside the gateway process. Python extensibility lives in the SDK and in sidecar webhooks.
- Licence-gated features: everything is in the open-source release.

---

## 2. Technology choices

| Concern | Choice | Why |
|---|---|---|
| Core library + gateway | **Rust** (tokio, hyper 1.x, axum, tower, reqwest/hyper-util) | Predictable tail latency with no GC pauses, low memory per stream, and very high connection concurrency. Most importantly, one implementation of provider adapters, router, pricing and caching serves both the gateway **and** the Python SDK (via PyO3). |
| Python SDK | **PyO3 + maturin** wheel `llmvega`, with Pydantic v2 response models and an asyncio bridge (`pyo3-async-runtimes`) | Reuses the Rust core. There are no duplicate adapters to keep in sync. |
| Dashboard | **Next.js 15 (App Router) + TypeScript + React 19**, TanStack Query, TanStack Table, shadcn/ui (Radix) + Tailwind, Recharts, react-hook-form + zod | A mature ecosystem. Server-side pagination and filtering are natural. The typed API client is generated from OpenAPI. |
| API schema | **OpenAPI 3.1** generated from Rust handlers (`utoipa`) | A single source for the dashboard client, contract tests and docs. |
| System of record | **PostgreSQL 15+** | Relational integrity, partitioning for logs, row-level security, `LISTEN/NOTIFY`, advisory locks. |
| DB access | **sqlx** (compile-time checked queries) + **sqlx migrations** | No ORM magic, explicit SQL, checked at build time. |
| Shared fast state | **Redis 7 / Valkey** via the `redis` crate: one server for routing state, counters and keys; the response cache can also use Sentinel or a cluster | Rate-limit counters (Lua), spend counters, router state (latency, usage, cooldowns), auth cache, response cache, usage stream, pub/sub invalidation. |
| Analytics at scale (optional) | **ClickHouse** exporter | For deployments that need multi-billion-row log analytics. Postgres stays the default. |
| Object storage | S3-compatible (S3, GCS interop, MinIO, Azure Blob adapter) | Managed files, batch inputs, cache backends, log archives. |
| Plugins | HTTP webhook contracts (`llmvega.plugin.v1`, `llmvega.guardrail.v1`) | Custom logic in any language, isolated in its own process, with time limits and breakers (ADR-010). |
| Observability | **OpenTelemetry** (traces, metrics) + Prometheus exposition + `tracing` JSON logs | Industry standard, and covers most vendor integrations through OTLP. |
| Crypto | `ring`/`aws-lc-rs`: HMAC-SHA256 for key hashing, AES-256-GCM envelope encryption, Argon2id for passwords | Well-reviewed primitives. |
| Testing | `cargo nextest`, `insta` snapshots, `wiremock`, `testcontainers` (Postgres, Redis, MinIO, Qdrant), `proptest`, pytest, Vitest, Playwright, k6 | See §13. |
| Packaging | Distroless multi-arch Docker images, Helm, Terraform | See §12. |

---

## 3. System overview

```
                         ┌──────────────────────────────────────────────────────────┐
  OpenAI / Anthropic /   │                 DATA PLANE  (lv-gateway, role=gateway)   │
  Gemini SDKs, curl, ───▶│  ingress → auth → pre-call pipeline → router → adapter ──┼──▶ LLM providers
  LLMVega SDK         │        ▲            │  (limits, budgets,    │   (retries,  │
                         │        │            │   guardrails, cache)  │   fallbacks) │
                         │        │            ▼                       ▼              │
                         │   auth cache   post-call pipeline ◀── normaliser/stream    │
                         │   (L1 → Redis)  (guardrails, cost, headers) ─▶ UsageEvent ─┼──┐
                         └────────┬─────────────────────────────────────────────────┘  │
                                  │ Redis: counters · router state · cache · pub/sub   │ Redis Stream
                                  ▼                                                    ▼  lv:usage
 ┌──────────────────────────────────────────┐       ┌─────────────────────────────────────────────┐
 │ CONTROL PLANE (lv-gateway, role=control) │       │ BACKGROUND WORKERS (lv-gateway, role=worker)│
 │ /key /team /organization /project /user  │       │ usage-writer (batch → Postgres)             │
 │ /model /credentials /budget /guardrails  │       │ budget-reset, key-rotation, expiry          │
 │ /policies /cache /router /config /audit  │       │ health-checker, batch-poller, retention     │
 │ /spend /global/* analytics, SSO, SCIM    │       │ alert-dispatcher, exporters                 │
 └───────────────┬──────────────────────────┘       └──────────────────┬──────────────────────────┘
                 │                                                     │
                 ▼                                                     ▼
        ┌──────────────────┐   LISTEN/NOTIFY + Redis pub/sub   ┌───────────────────┐
        │   PostgreSQL     │ ─────────── config versions ─────▶│ all gateway pods  │
        └──────────────────┘                                   └───────────────────┘
                 ▲
                 │ REST (OpenAPI client)
        ┌──────────────────┐          ┌──────────────────────────────────────┐
        │ Admin Dashboard  │          │ OBSERVABILITY PLANE                  │
        │ (Next.js)        │          │ /metrics, OTLP traces, exporters     │
        └──────────────────┘          │ (Langfuse, Datadog, S3, webhook, …), │
                                      │ alerts (Slack, Teams, email, PD)     │
                                      └──────────────────────────────────────┘
```

**One binary, three roles.** `llmvega serve --role gateway|control|worker|all`. A small deployment runs `all` in one process. A large deployment scales each role on its own: many gateway pods, two control pods, and N workers. Every role shares the same crates and config loader.

---

## 4. Repository layout

```
llmvega/
├── crates/
│   ├── lv-types/          canonical request/response types (OpenAI-shaped), LvError taxonomy
│   ├── lv-http/           pooled HTTP clients, timeouts, retries primitives, SSE/event-stream/NDJSON decoders, SSRF-safe fetcher
│   ├── lv-auth-schemes/   bearer, api-key, Azure AD, AWS SigV4 + credential chain, GCP ADC/SA/WIF, OCI, IBM IAM
│   ├── lv-providers/      adapter traits + native adapters + data-driven compat registry (providers.toml)
│   ├── lv-pricing/        catalog loader (upstream JSON import), overrides, CostCalculator (rust_decimal), tokenizers
│   ├── lv-router/         Router, strategies, cooldowns, circuit breaker, fallbacks, retries, scheduler; state via `RouterState` trait (memory | Redis)
│   ├── lv-cache/          CacheBackend trait and backends for exact matches, cache-key builder
│   ├── lv-guardrails/     Guardrail trait, built-ins (PII, secrets, keywords, injection heuristics, tool policy), vendor adapters, policy engine
│   ├── lv-limits/         rate limiter + budget enforcer (Redis Lua scripts + local fallback)
│   ├── lv-observability/  request log events, exporters and their delivery
│   ├── lv-store/          Postgres repositories (scoped), migrations, encryption, audit writer
│   ├── lv-config/         YAML/env/DB config model, validation (JSON Schema), config import tool
│   ├── lv-core/           the SDK-level façade: completion/embedding/... + Router wiring (no HTTP server, no DB)
│   ├── lv-gateway/        axum app: data-plane routes, management API, auth middleware, workers, CLI (`llmvega` binary)
│   └── lv-py/             PyO3 bindings for lv-core
├── sdk/python/            Python package (pure-Python layer: Pydantic models, exceptions, callbacks, Client for management API)
├── dashboard/             Next.js admin UI
├── migrations/            SQL migrations
├── config/                example configs, providers.toml, pricing overrides
├── deploy/                docker/, compose/, helm/, terraform/, grafana/
├── tests/                 cross-component: contract/, e2e/, isolation/, load/ (k6), live/ (real providers)
├── tools/mock-provider/   deterministic mock of OpenAI/Anthropic/Bedrock/Gemini APIs incl. fault injection
└── docs/
```

**Dependency rule:** the arrows only point downward. `lv-core` has no dependency on the store, the gateway or Postgres, so the SDK stays light. `lv-gateway` composes everything.

---

## 5. Data plane

### 5.1 Request lifecycle (chat completion)

```
 1. ingress           axum route → body limit → ingress codec decodes the wire format into the IR (§5.2)
 2. authenticate      extract key (Authorization | x-api-key | api-key | x-goog-api-key | custom header) or JWT
                      → AuthContext {key, user, team, org, project, end_user, role, effective limits, policies}
                      → L1 moka (TTL 5s, size-bounded) → Redis (TTL 60s) → Postgres; invalidated via pub/sub on mutation
 3. authorize         route allowed? model allowed (key ∩ team ∩ org ∩ project ∩ access groups)? blocked/expired?
 4. resolve           alias resolution (key → team → global), enforced params, tags, end-user id, metadata;
                      an auto-router's name becomes the model it chooses (semantic or complexity),
                      then a routing plugin may choose again
 5. pre-call hooks    in order: limits.check_and_reserve (RPM/TPM/parallel, all scopes, 1 Redis round trip)
                                budgets.check (all scopes, same round trip)
                                cache.lookup  ── hit → skip to 9 with cached response
                                guardrails[pre_call] (parallel where independent)
                                plugins[pre_call]
 6. route             Router.pick(model_group, ctx) → Deployment (strategy + filters: health, cooldown,
                      context window, region, tags, deployment rpm/tpm, provider budget)
 7. call              adapter.transform_request → HTTP → adapter.transform_response | ChunkDecoder
                      during_call guardrails run concurrently; a violation cancels the upstream future
                      on error: classify → retry (same group, other deployment) per retry_policy → cooldown
                      bookkeeping → fallbacks (generic | context_window | content_policy)
 8. post-call hooks   guardrails[post_call] (streaming: incremental, or buffered if guardrail requires full text)
                      cost = CostCalculator(usage, pricing(deployment))
                      limits.reconcile (actual tokens vs reservation), cache.store
 9. respond           JSON or SSE; headers x-llmvega-{call-id, model-id, model-group, response-cost,
                      cache-hit, attempted-retries, attempted-fallbacks, applied-guardrails}, x-ratelimit-*
10. emit (async)      UsageEvent → Redis Stream (WAL fallback); once recorded, → export stream; metrics
```

Steps 2 to 5 use **one Redis round trip** in the common case. The auth object comes from L1, and limits plus budgets are checked in a single pipelined Lua call. Postgres is never touched on the hot path once caches are warm.

### 5.2 Internal representation (IR)

We do **not** use OpenAI Chat Completions as the internal format. Chat Completions is the least expressive of the major APIs. Anthropic content blocks (thinking with signatures, citations, server tool results), Responses API items (reasoning items, built-in tool calls, `previous_response_id`) and Gemini parts (grounding, executable code, inline files) lose information when forced through it. Using it as a pivot format makes every translation lossy.

LLMVega defines its own IR in `lv-types`:

```
Conversation { system: Vec<Block>, turns: Vec<Turn>, tools: Vec<ToolDef>, generation: GenerationParams,
               output: OutputSpec (text | json_schema | modalities), reasoning: ReasoningSpec,
               cache_hints: Vec<CacheHint>, provider_options: Map<ProviderId, Value> }
Turn  { role: User|Assistant|Tool, blocks: Vec<Block> }
Block = Text{text, citations} | Image{source} | Audio{source} | Video{source} | Document{source, mime}
      | Thinking{text, signature, redacted} | ToolCall{id, name, args} | ToolResult{id, blocks, is_error}
      | ServerTool{kind, payload}  /* web search, code exec, … */ | Opaque{provider, raw}  /* lossless escape hatch */
```

- Every ingress format (`/v1/chat/completions`, `/v1/responses`, `/v1/messages`, `generateContent`) has a **codec**: `decode(wire) -> IR` and `encode(IR) -> wire`. Every provider adapter maps IR ↔ provider format. That makes N codecs plus M adapters, instead of N×M translations.
- `Opaque` blocks carry provider-native content that has no IR equivalent. Content is passed through, never dropped, when the target provider matches the origin.
- `provider_options` is a namespaced map (`provider_options.anthropic.*`, `provider_options.bedrock.*`). It replaces untyped `extra` passthrough, so provider-specific parameters are explicit and validated per adapter.
- A **lossiness report** records every field dropped or emulated (for example `json_schema → forced tool call`). It goes into the request log, and into the `x-llmvega-transform-warnings` header when debug is enabled.
- When the ingress format and provider format are the same, a **native passthrough path** skips IR conversion entirely. This preserves the request byte for byte, while the gateway still extracts usage for accounting.

### 5.3 Provider adapter model

```rust
trait ChatAdapter: Send + Sync {
    fn id(&self) -> ProviderId;
    fn supported_params(&self, model: &str) -> &ParamSupport;
    fn plan(&self, conv: &Conversation, policy: UnsupportedPolicy) -> Result<TransformPlan, LvError>; // drop | emulate | reject, per feature
    fn build_request(&self, conv: &Conversation, plan: &TransformPlan, dep: &DeploymentParams, creds: &Credentials) -> Result<HttpRequest, LvError>;
    fn parse_response(&self, resp: HttpResponse, ctx: &CallCtx) -> Result<ModelOutput, LvError>; // IR output + usage
    fn stream_decoder(&self) -> Box<dyn ChunkDecoder>;         // SSE | AWS event-stream | NDJSON | JSON array
    fn parse_event(&self, raw: RawEvent, st: &mut StreamState) -> Result<Vec<OutputDelta>, LvError>;
    fn classify_error(&self, status: u16, headers: &HeaderMap, body: &[u8]) -> LvError;
}
// plus EmbeddingAdapter, ImageAdapter, AudioAdapter, RerankAdapter, ResponsesAdapter, MessagesAdapter,
// FilesAdapter, BatchAdapter, ModerationAdapter, OcrAdapter, SearchAdapter, VideoAdapter, VectorStoreAdapter
```

- **Auth schemes are composable.** `AuthScheme::sign(&mut HttpRequest)` covers bearer, SigV4 and GCP tokens. Credential providers cache short-lived tokens and refresh them ahead of expiry.
- **The compat registry** (`config/providers.toml`) has one entry per OpenAI-compatible provider: `base_url`, `api_key_env`, param renames and drops, `max_tokens` naming quirks, a reasoning field, and supported endpoints. A built-in `OpenAiCompatAdapter` interprets the entry.
- **The capability matrix** (`/providers/capabilities`) is generated from the registered adapters. A test fails if the matrix and the adapters disagree.
- **HTTP clients** are pooled per (provider, base_url, TLS/proxy config), with HTTP/2 where the upstream supports it, keep-alive, and tuned connect/read timeouts.

### 5.4 Router

- **State interface:** `RouterState` holds latency windows, TTFT windows, per-minute usage, in-flight counts, cooldowns, breaker state, and round-robin cursors. It has an in-memory implementation (SDK, single node) and a Redis implementation (multi-node). Redis writes are batched and asynchronous. Reads use a 1-second local snapshot, which avoids a Redis read on every pick. The exception is usage-based routing, which reads usage atomically.
- **Strategies** (trait `Strategy::pick(&[Candidate], &ReqCtx) -> Option<DeploymentId>`): `simple-shuffle` (weighted), `round-robin`, `least-busy`, `latency-based-routing`, `usage-based-routing-v2`, `cost-based-routing`, `tag-based`, `auto-router` (embedding similarity), `complexity`. Custom strategies can be loaded as WASM.
- **Filters run before the strategy:** blocked or disabled deployments, health (when enabled), cooldown or open breaker, context-window fit (pre-call checks), region, tags, deployment rpm/tpm/parallel headroom, provider budget, then priority order (`order`). Only the lowest order with eligible candidates is considered.
- **Failure handling:** `RetryPolicy` per error class (counts and backoff: exponential with full jitter, floor at `retry_after`, honour the upstream `Retry-After`). `CooldownPolicy` uses `allowed_fails` / `allowed_fails_policy` per error class within a 1-minute window, with immediate cooldown on 401, 404 and 429 (configurable). An explicit circuit breaker on top has a half-open probe count. Fallbacks are tried after retries run out, chosen by error class, up to `max_fallbacks`, with loop detection.
- **Scheduler:** when every candidate is saturated, requests with `priority` wait in a Redis-backed priority queue up to the timeout, instead of failing immediately.

### 5.5 Streaming

`StreamNormaliser` wraps the upstream byte stream. It decodes events, maps them to IR output deltas, re-encodes them in the ingress wire format, accumulates content, tool-call deltas and usage, and applies streaming guardrails. Finalisation (cost, usage event, cache store) happens on the last chunk, or on error or client disconnect. When the client disconnects, the upstream request is dropped, which cancels it, and the partial usage is billed (configurable). Back-pressure flows end to end through hyper bodies; nothing is buffered without bound.

---

## 6. Control plane

- **API style:** our own resource-oriented REST API under `/admin/v1` (§6a). Every route is described in OpenAPI 3.1, which generates the dashboard client, the SDK's admin client and the CLI.
- **Layering:** handler → service (business rules, authorization) → repository (`lv-store`, scoped SQL) → Postgres. Each service method runs in a transaction that also writes the audit row and emits a `config_version` bump.
- **Propagation:** each management transaction issues `pg_notify('lv_invalidate', <action>)`, which PostgreSQL delivers only on commit. Gateway instances listen and clear their auth cache; a lost connection also clears it, and `auth.key_cache_ttl_secs` bounds staleness if a notification is missed. Redis pub/sub is not used for this: PostgreSQL is always present when virtual keys are, and the notification is atomic with the change. Note that `LISTEN` needs a session-mode connection, so a transaction-mode pooler must not sit on this path. Reloading model and router config on a version change arrives with database-managed models.
- **External identities:** a provider says who someone is; their team here decides what they may use. A subject seen before is that user. A new subject links to an existing account only through an email the provider asserts is verified, because anyone can register someone else's unverified address at a provider. Groups map to roles for as long as the token or session lasts and are never written as bindings, so removing someone at the provider takes effect when their token does. Only asymmetric signatures are accepted.
- **Authorization: permissions bound to scopes, not a fixed role enum.**
  - A **permission** is `resource:action` (`keys:create`, `keys:read`, `teams.members:write`, `spend:read`, `models:manage`, `guardrails:manage`, `audit:read`, …). Each route declares exactly one.
  - A **role** is a named set of permissions. Built-in presets: `owner`, `admin`, `viewer`, `developer`, `billing`. Admins can define custom roles.
  - A **role binding** is `(principal, role, scope)`, where the scope is `instance | org:{id} | team:{id} | project:{id}`. A binding grants its permissions within that scope and the scopes beneath it.
  - Evaluation: `allowed(principal, permission, resource) = ∃ binding where role ∋ permission and binding.scope ⊇ resource.scope`. Resolved bindings are cached in `AuthContext`.
  - This covers platform admins, read-only admins, org admins, internal users and viewers, and team admins and members, without any of them being a special case. Virtual keys carry a separate, narrower set of **key scopes** (`inference`, `admin`, `admin:read`, `admin:<permission>`) that replace `key_type` and `allowed_routes`; a scope only narrows what the key's user holds. A key's model access is its `models` list, which binds every route to a model: the requested one, fallbacks named in the request, and fallbacks configured in `routing`. A restriction therefore outranks availability: a caller limited to a model gets its error during an outage rather than an answer from a model outside the list.

### 6a. Management API design

| Convention | Rule |
|---|---|
| Base path | `/admin/v1`. Breaking changes go to `/admin/v2`, with v1 kept alive for at least 2 minor releases. |
| Resources | Plural nouns, ids in the path: `/admin/v1/keys`, `/keys/{key_id}`, `/teams/{team_id}/members/{user_id}`, `/organizations/{org_id}/teams`, `/projects/{project_id}/keys` |
| Verbs | `GET` list/get, `POST` create, `PATCH` partial update (JSON Merge Patch), `PUT` only for full replacement of settings documents, `DELETE` delete. State changes that are not CRUD are explicit sub-resources: `POST /keys/{id}:rotate`, `:block`, `:unblock`, `POST /budgets/{id}:reset` |
| Identifiers | Keys are referenced by `key_id` (a UUID), **never** by the secret or its hash in URLs. The secret appears once, in the create/rotate response. |
| Pagination | Cursor based: `?limit=50&cursor=…` → `{data: [...], next_cursor, has_more}`. No offset paging on large tables. |
| Filtering & sorting | Plain query parameters declared per resource and listed in the OpenAPI document: `?team_id=…&user_id=…`. Lists are ordered by id. Sorting arrives with the dashboard, when a screen needs it. |
| Errors | RFC 9457 `application/problem+json`: `{type, title, status, detail, instance, code, errors[]}` with stable machine-readable `code`s. |
| Concurrency | `ETag` on every mutable resource (its version, `updated_at` in microseconds). `If-Match` is honoured on `PATCH`, `DELETE` and key actions, checked under the row lock, and answers 412 when stale. It is optional today; it becomes required on settings-like resources when those exist. `If-None-Match` on reads answers 304. |
| Idempotency | `Idempotency-Key` on every management `POST`, scoped to the caller. Successes replay for 24 h with `idempotency-replayed: true`; failures changed nothing, so the key is released. The same key on a different request answers 422; while the first is running, 409 with `Retry-After`. A replay of key creation must return the secret, so responses are stored encrypted (ChaCha20-Poly1305) under a key derived from the pepper and the client's idempotency key, and only a hash of that key is stored. The request runs to completion even if the client disconnects. An instance dying between commit and recording its response leaves a claim that can be retaken after 60 s, so that one case can repeat. |
| Bulk | `POST /admin/v1/keys:batchUpdate`, `/users:batchCreate`, `/teams/{id}/members:batchAdd`: up to 100 items, each authorized and applied independently, answering 200 with a per-item result array. |
| Analytics | One query endpoint instead of dozens of per-entity variants: `POST /admin/v1/usage:query` with `{metrics: [spend, tokens, requests, error_rate, p95_latency], group_by: [team, model, day], filters, time_range, granularity}`. The dashboard, exports and the SDK all use it. `GET /admin/v1/requests` and `/requests/{id}` serve the request log. |
| Async jobs | Long operations (exports, bulk imports, key-encryption rotation) return `202` + `/admin/v1/operations/{id}`. |
| Auth | Bearer admin key; a dashboard session cookie, with `x-csrf-token` on every state-changing request; or an external identity (JWT, introspected token, trusted-proxy header). All resolve to the same principal: a user acting within their role bindings. There is deliberately no master-key dashboard login: the master key invites the first owner, so a stolen session never equals the master key. |
| Docs | OpenAPI 3.1 at `/admin/v1/openapi.json` and from `llmvega openapi`, built from the handlers' own types. Tests check it lists exactly the routes and call every operation; `make openapi-check` validates it. A rendered reference arrives with the dashboard. |

Data-plane endpoints keep their industry-standard paths (`/v1/chat/completions`, `/v1/messages`, `/v1/responses`, `/v1beta/models/{m}:generateContent`, …), because client SDKs hard-code them. Operational endpoints use `/healthz`, `/readyz` and `/metrics`.

---

## 7. Data model (PostgreSQL)

Typed columns are used for everything we query or enforce. `metadata JSONB` is kept only for user-defined metadata. IDs are UUIDv7 (time-ordered), except API key hashes. Every table has `created_at`, `created_by`, `updated_at` and `updated_by`.

### 7.1 Tenancy and identity

| Table | Key columns | Notes |
|---|---|---|
| `organizations` | id, alias, budget_id → budgets, blocked, metadata | |
| `teams` | id, organization_id → organizations, alias, blocked, budget_id, default_member_budget_id, allow_guardrail_config, metadata | index (organization_id), unique (organization_id, alias) |
| `projects` | id, team_id → teams, alias, description, budget_id, blocked, metadata | |
| `users` | id, email (unique, citext), sso_subject (unique), password_hash (argon2id), password_reset_required, budget_id, blocked, metadata | |
| `organization_members` | (organization_id, user_id) PK, budget_id | membership only; authority comes from role_bindings |
| `team_members` | (team_id, user_id) PK, budget_id | membership only |
| `roles` | id, name (unique per scope owner), builtin bool, permissions text[] | presets + custom roles |
| `role_bindings` | id, principal_type (user/group/service_account), principal_id, role_id → roles, scope_type (instance/org/team/project), scope_id | unique (principal, role, scope); index (principal_type, principal_id) |
| `groups`, `group_members` | IdP/SCIM groups that can hold role bindings | |
| `end_users` | id (external id), budget_id, allowed_region, blocked, default_model, metadata | |
| `invitations` | id, user_id, token_hash, expires_at, accepted_at | |
| `sessions` | id, user_id, token_hash, expires_at, ip, user_agent | dashboard sessions |
| `sso_config`, `scim_tokens` | | |

### 7.2 Access

| Table | Key columns | Notes |
|---|---|---|
| `api_keys` | id, key_hash (unique, HMAC-SHA256), key_prefix, key_last4, alias, scopes text[] (key scopes, §6), user_id, team_id, project_id, organization_id, budget_id, expires_at, blocked, allowed_cache_controls text[], enforced_params text[], metadata, last_active_at, rotation_count, auto_rotate, rotation_interval, next_rotation_at, previous_key_hash, previous_key_valid_until | indexes: (team_id), (user_id), (organization_id), (expires_at), partial on blocked |
| `deleted_api_keys`, `deleted_teams` | snapshot + deleted_at/by | archive |
| `model_permissions` | (subject_type, subject_id, model_ref) | subject is key/team/user/org/project; model_ref is a model group, access group or wildcard. Replaces the `models String[]` columns so it can be indexed and joined |
| `access_groups` | id, name, description | |
| `access_group_members` | (access_group_id, resource_type, resource_id) | resource is a model group, MCP server or agent |
| `object_permissions` | (subject_type, subject_id, object_type, object_id, actions) | MCP servers/tools, vector stores, agents, search tools |
| `rate_limits` | (subject_type, subject_id, model_group NULLABLE) PK, rpm, tpm, tpd, max_parallel, limit_type (guaranteed/best_effort/dynamic), priority | one row per scope and optional model |
| `jwt_key_mappings` | jwt_subject, key_id | |

### 7.3 Models and routing

| Table | Key columns | Notes |
|---|---|---|
| `credentials` | id, name (unique), provider, ciphertext, dek_wrapped, kek_id, info | envelope-encrypted |
| `deployments` | id, model_group, provider, provider_model, api_base, api_version, region, credential_id → credentials, inline_secret_ciphertext, weight, order, rpm, tpm, max_parallel, timeout_ms, stream_timeout_ms, tags text[], team_id (team-scoped BYOK), blocked, params JSONB (provider-specific extras), model_info JSONB (overrides) | index (model_group), (team_id) |
| `model_aliases` | (scope_type, scope_id, alias) PK, target_model_group, hidden | global/team/key |
| `router_settings` | (scope_type, scope_id) PK, settings JSONB (validated against a schema), version | global/team/key overrides |
| `fallbacks` | (scope_type, scope_id, model_group, kind) PK, targets text[] | kind: generic, context_window, content_policy |
| `pricing_catalog` | model_key PK, provider, mode, fields JSONB (typed in code), source, synced_at | imported upstream catalog |
| `pricing_overrides` | model_key or deployment_id, fields | |
| `deployment_health` | deployment_id, checked_at, status, latency_ms, error | partitioned by month |
| `config_entries` | key PK, value JSONB, version | general settings managed through the DB |

### 7.4 Spend and limits

| Table | Key columns | Notes |
|---|---|---|
| `budgets` | id, max_budget numeric(20,10), soft_budget, duration, reset_at, timezone, temp_increase, temp_increase_expires_at, model_max_budget JSONB | shareable |
| `spend_counters` | (subject_type, subject_id, window_start) PK, spend numeric, tokens bigint, requests bigint | authoritative copy of the Redis counters, reconciled by usage-writer |
| `model_spend` | (subject_type, subject_id, model_group, window_start) PK, spend | per-model budgets |
| `request_logs` | request_id PK (with started_at), call_type, api_key_id, user_id, team_id, project_id, organization_id, end_user_id, model_group, deployment_id, provider, api_base, status, http_status, error_class, prompt_tokens, completion_tokens, cached_read_tokens, cache_write_tokens, reasoning_tokens, cost numeric, cost_breakdown JSONB, started_at, first_token_at, ended_at, cache_hit, cache_key, tags text[], session_id, requester_ip, retries, fallbacks text[], guardrails JSONB, messages JSONB NULL, response JSONB NULL, metadata JSONB | **range-partitioned by day** on started_at. Indexes per partition: (api_key_id, started_at), (team_id, started_at), (user_id, started_at), (end_user_id), (session_id), (model_group, started_at), GIN(tags) |
| `usage_daily` | (day, dimension_type, dimension_id, api_key_id, model_group, deployment_id, provider, endpoint) PK, prompt/completion/cache_read/cache_write/reasoning tokens, spend, requests, successes, failures, total_latency_ms, cache_hits | upsert increments. Dimensions: user, team, org, project, end_user, tag, global, tool, guardrail |
| `error_logs` | id, at, deployment_id, model_group, error_class, http_status, message (redacted), request_id | partitioned |
| `managed_files`, `managed_batches`, `managed_vector_stores`, `managed_objects` | unified id, owner scope, per-deployment provider ids, status | |

### 7.5 Governance

| Table | Key columns |
|---|---|
| `guardrails` | id, name (unique), kind (vendor/builtin/plugin), mode[], default_on, config JSONB (validated per kind), secret refs, team_id, status (active/pending/rejected) |
| `policies` | id, name, version, status, conditions (CEL), guardrail_ids[], parent_policy_id. Unique (name, version) |
| `guardrails` (sealed), `guardrail_attachments` (guardrail, target_type key/team/project/organization/model/tag, target_id) | |
| `guardrail_metrics_daily` | (day, guardrail_id, outcome) counts, latency |
| `audit_log` | id, at, actor_type, actor_id, actor_ip, action, object_type, object_id, before JSONB (redacted), after JSONB (redacted), request_id. Append-only: the app's DB role lacks UPDATE/DELETE on this table |
| `alert_rules` (instance-only), `alert_state` (rule, fingerprint, active, last_sent_at: one send between instances), `alert_notifications` (30 days), `scheduled_runs` (job, day: once-a-day work) | |
| `prompts` (versioned), `mcp_servers`, `mcp_tool_permissions`, `mcp_user_credentials`, `search_tools`, `pass_through_routes`, `cache_config`, `ui_settings`, `tags` | |
| `idempotency_keys` (principal, key, request_hash, response, expires_at), `operations` (async admin jobs) | |
| `jobs` (leader-elected scheduled jobs: name PK, last_run_at, next_run_at, owner, lease_until), `worker_heartbeats` | |

### 7.6 Integrity, transactions and retention

- Foreign keys are used everywhere, with `ON DELETE RESTRICT` for anything financial. Teams and keys are archived to `deleted_*` tables, never hard-deleted on cascade.
- **Monetary values** are stored as `numeric(20,10)` and computed with `rust_decimal`. There is no floating-point drift in budgets.
- **Retention:** log and health tables are partitioned. The retention job drops whole partitions older than the configured period (default: request_logs 90 days, error_logs 30 days, deployment_health 14 days, audit_log never). Before dropping, partitions can optionally be archived to S3 as Parquet.
- **Row-level security** is forced on tenant tables as a backstop. Each transaction states its scope with `set_config` (`lv.scope_all`, `lv.scope_orgs`, `lv.scope_teams`, `lv.scope_projects`, `lv.scope_user`, and `lv.scope_parent_*` for read-only ancestors). With no scope set, tenant tables show no rows. The scope comes from the union of a principal's grants, so it is coarser than a permission check: it says which tenants' rows can be touched at all. Authentication and background work use an explicit system scope. `users` and `roles` are instance-wide and not covered. The audit log has no update or delete policy, so it is append-only for everyone but a superuser. Superusers and `BYPASSRLS` roles skip all of this, so the gateway warns at startup if it connects as one.

---

## 8. Redis keyspace

| Key | Type | Purpose | TTL |
|---|---|---|---|
| `lv:auth:{key_hash}` | string (msgpack AuthContext) | auth cache | 60 s |
| `lv:rl:{scope}:{id}[:{model}]:{rpm\|tpm\|tpd}` | GCRA tat / token-bucket hash | rate limits | window + slack |
| `lv:par:{scope}:{id}` | zset (lease id → expiry) | max parallel requests (semaphore with leases) | lease 2× timeout |
| `lv:spend:{scope}:{id}:{window}` | float string (micro-USD integer) | real-time budget counters | until window end + 1 day |
| `lv:rt:{group}:{dep}:lat`, `:ttft` | list (capped) | latency routing | ttl config |
| `lv:rt:{dep}:usage:{minute}` | hash (rpm, tpm) | usage routing / deployment limits | 120 s |
| `lv:rt:{dep}:inflight` | counter | least-busy | — |
| `lv:cd:{dep}` | string (reason, until) | cooldowns | cooldown_time |
| `lv:cb:{dep}` | hash | circuit breaker | — |
| `lv:cache:{ns}:{hash}` | string (compressed response) | response cache | per policy |
| `lv:usage` | stream, consumer group `writers` | usage events | trimmed by MAXLEN ~ after ack |
| `lv:invalidate` | pub/sub channel | cache/config invalidation | — |
| `lv:queue:{group}` | zset by priority+ts | scheduler | — |

All multi-key operations in Redis Cluster use hash tags (`{scope:id}`), so each Lua script touches one slot. For requests that cover many scopes, the limiter pipelines one script call per slot and compensates if a later check fails.

---

## 9. Accounting, budgets and rate limits

### 9.1 Usage pipeline (exactly-once effect)

1. On completion, the gateway computes cost and `XADD`s a `UsageEvent{request_id, scopes[], tokens, cost, log payload}` to `lv:usage`. If `XADD` fails, the event goes to a local append-only WAL (fsync'd in batches). A replayer drains the WAL once Redis is back.
2. In the same step, the gateway `INCRBYFLOAT`s the real-time spend counters for each scope. This is what budget checks read. The increment is part of the post-call Lua script.
3. `usage-writer` workers (consumer group) read batches of up to 1000 events or 1 second. In **one transaction** they: `INSERT request_logs … ON CONFLICT (request_id, started_at) DO NOTHING RETURNING request_id`, apply `usage_daily` and `spend_counters` increments **only for rows actually inserted**, commit, and then `XACK`. Replays are therefore idempotent.
4. A reconciler periodically rewrites the Redis spend counters from `spend_counters`. This corrects drift after a Redis failover.

### 9.2 Budget check

Before the call, a Lua script reads the spend counters for every applicable scope: key, user, team-member, team, project, org, end-user, tags, and per-model variants. It compares them with the limits held in `AuthContext`. On failure, the gateway returns **HTTP 429** with `code: budget_exceeded`, a `retry-after` pointing at the next budget reset, and the exhausted scope. OpenAI SDK clients see a `RateLimitError` they already handle. The status can be changed to 402 via config. The check passes when `spend + estimated_min_cost < max_budget`. Soft budgets emit an alert event (deduplicated per window). Overshoot from concurrent in-flight requests is bounded by the parallel-request limit. Optionally (`strict_budget_reservation`), the estimated maximum cost is reserved and the reservation is reconciled afterwards.

### 9.3 Rate limiting

- **RPM** uses GCRA (one key, one atomic op, smooth).
- **TPM/TPD** use a token bucket. The pre-call reservation is `prompt_tokens(estimated) + min(max_tokens, model_max_output) × reservation_fraction`. Post-call reconciliation corrects it to actual usage.
- **Parallel requests** use lease-based semaphores, so crashed workers don't leak slots.
- **Dynamic / priority sharing**: the deployment capacity is split across active subjects by weight, with saturation measured from deployment usage keys.
- **Failure mode:** when Redis is unavailable, a per-pod local limiter applies `limit / expected_pods`. `limits.fail_mode = open | closed` decides whether budgets are enforced from the last-known values or the request is rejected.

---

## 10. Guardrails, caching, plugins

**Guardrail execution** (`lv-guardrails`, `lv-gateway::guardrails`). A guardrail is of one of two kinds: `builtin`, checks inside the gateway with no network call (personal data found by pattern and checksum, secrets by their shapes, words of your own, allow and deny lists of tools), or `webhook`, any service speaking the guardrail webhook contract (`llmvega.guardrail.v1`: the phase, the texts with their roles, the tools, and who asked, signed with `x-llmvega-signature`; the answer allows, blocks with a reason, or masks texts). Guardrails come from the configuration and `/admin/v1/guardrails` (sealed, instance administrators only), and apply to a request when on by default, for its model, attached (`/admin/v1/guardrail_attachments`) to its key, team, project, organization, model or tag, or named by the request (`guardrails` field or `x-llmvega-guardrails`; a request can add, never remove). The layer sits inside metering, so a block is recorded like any request. A request nothing applies to passes straight through. Every guardrail of a phase runs at once: `pre_call` before the model (block or mask what is sent), `during_call` alongside it (a block drops the call, cancelling it upstream; nothing is added when the guardrail answers first), `post_call` on the answer (a whole answer is blocked or masked; a stream is looked at a window at a time and either cut off at a block, nothing held up, or each window held until allowed). A webhook guardrail has a time limit with `on_error` allow or block, a breaker that skips it while it keeps failing, and a cache of verdicts by a hash of what was checked; connections are kept. What each guardrail made of a request is on the request log (`guardrails`), in `x-llmvega-guardrails` and in `llmvega_guardrail_checks_total` and `llmvega_guardrail_seconds`. `/admin/v1/guardrails/catalog` describes both kinds for choosing one. Versioned policy bundles with conditions are not built; attachments stand in for them.

**Caching.** `cache_key = namespace / keyed_blake3(call_type, route, region_limit, canonical_json(request), provider_headers)`, where the route is what the caller's access makes of the model name. The namespace comes from the team (or the key, then the user, if there is no team), so cached responses never cross tenant boundaries unless an admin configures a shared namespace, and never for a team's own models. A request's own `namespace` is hashed and filed under the tenant's. Only exact matches are served: a semantic cache is deferred, to avoid the risk of a wrong answer from a near match. Embedding requests are cached per input item, and only those missing go to the provider. Lookups come after admission, so a hit passes every check a request does and is counted by rate limits; it costs nothing and records what it saved. The metering layer stores a response once it has finished and succeeded, so failures and streams cut short are not kept, and neither is anything from a request that asked not to be logged. Entries outside the process are encrypted with a key derived from the pepper and tied to their key, so one that is altered or moved reads as a miss. A failing or slow backend is a miss too (`cache.lookup_timeout_ms`). Backends: memory, disk, Redis (one server, a master found through Sentinel and followed through failovers, or a cluster, over TLS with the system's authorities or one of the operator's), S3 and stores that speak its API, and Azure Blob. The object stores keep no lifetimes, so each entry carries its expiry: a read past it is a miss, and housekeeping removes what has expired and then the oldest past `cache.max_bytes`. Settings can be changed while running (`PUT /admin/v1/cache/settings`): they are kept sealed in the database, since they carry credentials, the backend is opened and tried before they are used, and every instance takes them up when told of the change.

**Background work.** Background responses (`background: true`) are stored as queued and run by the instance that took them, which renews a lease every 2 seconds and notices a cancellation from any instance at its next renewal; a run whose lease runs out (its instance stopped) is marked failed, never run twice. Batches (`/v1/batches`, OpenAI and Azure OpenAI) are handed through routing to a deployment of their model, with each request's model rewritten there, and followed up by whichever instance claims them (`FOR UPDATE SKIP LOCKED`); when one ends its result files come back as the owner's files and its usage is settled once, recorded as a `batch` request and counted against budgets at the catalog's batch prices. Files (`/v1/files`) are held in PostgreSQL, bound to their owner like stored responses.

**Realtime.** `GET /v1/realtime` relays a WebSocket to an OpenAI or Azure OpenAI deployment chosen by routing (`Engine::realtime` hands the connection attempt to the router, so a refused handshake fails over like a call). Messages go both ways unchanged; each `response.done` is recorded, costed (audio and text at their own rates) and charged to budgets as it arrives, and the key and budgets are checked again before every `response.create` is passed on.

**Pass-through.** A pass-through route forwards a provider's own API, or any service, as the caller sent it: the gateway's key is taken out and the provider's credentials put in by its adapter (`ProviderAdapter::pass_through`), which for Bedrock signs the request afresh, over a client that follows no redirects. The answer streams back unchanged through the same metering as every other call, which reads usage in whichever provider's format it is in, SSE or AWS event stream, and costs it by provider and model. Raw provider access is outside model allow-lists, so it takes its own scope, and guardrails, which cannot read every native format, rule it out where they apply.

**Secret managers.** `lv-secrets` reads `${secret:MANAGER:NAME[@VERSION][#FIELD]}` references from HashiCorp Vault, AWS Secrets Manager, Google Secret Manager and Azure Key Vault, signing in with the same credential sources as the Bedrock and Vertex AI adapters, and with an Entra ID client secret or managed identity for Key Vault. A configuration is read in two steps (`Config::draft`, then `Draft::finish`): references outside deployments' credentials are read once and substituted before the configuration is validated. A deployment's `api_key`, `credentials` and `headers` keep their references: the target carries a `SecretLookup`, and the executor's one preparation step (`exec::prepare`) expands them before every call from values the lookup refreshes in the background, so a rotated provider key reaches calls without a restart and no call waits on the manager. The same crate writes keys' secrets when they are made, rotated by hand or rotated on schedule; a key is made or rotated only once the write has succeeded (one made first is removed again if it fails).

**Plugins.** Custom logic runs outside the gateway, in services that speak `llmvega.plugin.v1` over HTTP (`plugins` in the configuration; there is no embedded interpreter and no WASM). The gateway calls a plugin at the points it names: `auth`, for credentials that are not the gateway's keys, answered with a key to act as or a user to find or create as for a JWT; `route`, after the caller's access to the model is known and before budgets and limits, answered with another group the caller may use and the order of a group's deployments (`ModelAccess::preferring`: the router narrows the group to those deployments before its health and capacity checks, then tries what remains in that order); `pre_call` and `post_call`, a middleware layer between guardrails and metering, which lets through, changes or refuses a request or a whole answer, and is shown a streamed answer after it has gone to the client; and `log`, which is an export destination like any other and so receives each request once it is on the record. Every call is time-limited, optionally signed as webhooks and guardrails are, and goes through a breaker; `on_error` decides whether a failure refuses the request or lets it through, except for `auth`, which always refuses. An auth plugin's answers are kept for `cache_secs`, and the administrative scopes it would grant are removed unless `allow_admin` is set.

**Dashboard.** `dashboard/` is a Next.js app that people open instead of the gateway. It serves its pages and passes `/admin/v1/*` and `/auth/*` through to the gateway (`src/lib/proxy.ts`), so the browser talks to one origin: the gateway's `HttpOnly` session cookie and its CSRF token work unchanged, and the gateway needs no CORS. Mailed links (`/reset-password`, `/accept-invitation`) are dashboard pages under `server.public_url`, and an SSO provider's redirect URI is the dashboard's `/auth/sso/{id}/callback`. The typed API client is generated from the gateway's own OpenAPI document (`scripts/dashboard-api.sh`; `--check` fails when it is stale). The browser's address reaches the gateway in `x-forwarded-for`, which the gateway believes only from `server.trusted_proxies`; since Next.js fills that header in from the socket only when a request arrives without one, the production entry point (`server/entry.mjs`) replaces it before Next.js runs, with the peer's address or, behind `LLMVEGA_TRUSTED_PROXIES`, the right-most untrusted hop, so a browser cannot choose the address sign-in throttling and IP allow-lists see. What a screen shows follows `/admin/v1/me` with the gateway's own permission rules; the gateway still decides every request.

**Models and credentials added at run time.** Besides the config file's model groups, `stored_models` rows add deployments that every instance loads (`runtime::refresh`, on the notification every audited change sends) and the router merges in: `Router::set_stored_groups` replaces the groups in use as a whole, each the file's group with the stored deployments of the same name appended, or a group of the stored ones alone, so a request reads one consistent set with a single lock and an `Arc` clone. Their secrets, and named `credentials` they may share, are sealed like teams' models (`credential:<id>`, `stored_model:<id>` key contexts) and opened only to build the target. What they may hold follows the teams' rules even for instance administrators: plain credential values only, stated outright unless the provider needs none (`ProviderAdapter::requires_credentials`), and never the cloud metadata service as an address, so that rights in the database never become the gateway's own files, roles or cloud identity.

---

## 11. Observability plane

- **`LogEvent`** (`lv-observability`, schema `llmvega.request.v1`) is the single payload every exporter receives. It is built from the usage event after that is on the record, so a destination never hears of a request the totals do not count, and each destination's redaction (bodies only with `include_bodies`, identities left out with `redact_identities`) is applied before it leaves.
- **Exporters** (webhook, OTLP/HTTP logs, S3/GCS/Azure Blob) run in the gateway process. The usage writer hands newly recorded events to one Redis stream (`<namespace>:export`), which every destination reads as a consumer group of its own: a slow destination holds up no other, and any instance takes over a batch another left (after `claim_after_secs`). Without Redis, events wait in a bounded queue in the process. A batch is retried with growing pauses for `retry_for_secs`, then dead-lettered and counted; the stream is trimmed to what some destination has yet to read, and capped at `max_backlog`. Destinations come from the configuration file and from `/admin/v1/log_destinations`, sealed in the database; an organization's or a team's own hear only of their requests and may send only under `exports.allowed_destinations`.
- **Metrics:** Prometheus `/metrics` on the gateway, off by default and behind its own bearer token, with request, latency, token, spend, budget, deployment-health, usage-pipeline and cache metrics under a `llmvega_` prefix. Labels come from configuration and never from callers; tenant labels are opt-in.
- **Tracing:** OTEL spans for `auth`, `budget.check`, `rate_limit.check`, `guardrail:{name}`, `router.pick`, one `provider.call` per attempt, and `cache`, sent over OTLP/HTTP. An incoming W3C `traceparent` is continued, and propagated upstream when enabled. Individual database and Redis calls have no spans of their own yet.
- **Alerting** (`lv-gateway::alerts`), by email. Rules from `alerts.rules` and `/admin/v1/alert_rules` name the addresses and the kinds of alert they want; `budgets.alert_emails` acts as one more rule for budget crossings. Every gateway instance watches, every `check_every_secs`: deployments and whole model groups out of rotation (breaker open or health check failing, for `down_for_secs`), failure spikes (answers of 500 or more, over a window, per model group) and slow requests (to a stream's first token) from the request log, requests still without an answer after `hanging_after_secs`, the database and routing state, log destinations giving batches up, and yesterday's spend once a day; budget crossings are raised by the increment that crosses. Instances agree through `alert_state`: a rule is told of an alert (rule, fingerprint) by whichever instance claims it first, again only after the rule's repeat time while it lasts, and once more when it is over. A claim whose mail could not be sent is given back for the next look; while the database cannot be reached, each instance decides for itself. What was sent is kept 30 days in `alert_notifications` (`/admin/v1/alerts`). Slack, Microsoft Teams, Discord, PagerDuty and webhook channels are not built; they come in a later stage.
- **FOCUS cost files** (`lv-gateway::focus`): the daily rollups as FinOps FOCUS 1.4 Cost and Usage rows (one per day, key, team, project, organization, model group, deployment, provider and call type; the organization is the billing account and the team the sub account), on demand as a `focus` export and, with `focus`, as a daily CSV in an S3 or Azure bucket, written once between instances through `scheduled_runs`.

---

## 12. Production engineering

| Concern | Design |
|---|---|
| Scaling | Gateway pods are stateless; scale on CPU and concurrent streams (HPA). Control and worker roles scale separately. Workers use leader election through Postgres advisory locks for singleton jobs (budget reset, rotation, retention), and consumer groups for parallel jobs (usage-writer, exporters). |
| Timeouts | Server read-header/body timeouts; upstream connect, first-byte, first-token and total timeouts; DB statement timeout; Redis command timeout. |
| Graceful shutdown | SIGTERM → readiness 503 → stop accepting → wait for in-flight requests (streams included) up to `shutdown_grace` → flush usage buffer and exporters → exit. `/health/drain` triggers the same sequence. |
| Health | `/healthz` (process up), `/readyz` (DB and Redis reachable, config loaded, migrations current; `?verbose` for details), `/admin/v1/deployments/health` (upstream deployment health; admin only), `POST /admin/v1/system:drain`. |
| Migrations | `llmvega migrate` runs under an advisory lock, as a Helm pre-upgrade Job or an init container. Migrations follow the expand/contract pattern so rolling deploys stay safe. |
| Secrets | Provider credentials are envelope-encrypted (AES-256-GCM per record, with the KEK from `LV_ENCRYPTION_KEY` or KMS: AWS, GCP, Azure Key Vault, Vault Transit). `llmvega keys rotate-kek` re-wraps the DEKs. Secret-manager references (`secret://aws/...`) are resolved and cached with a TTL. |
| Keys | `sk-lv-` + 43 base62 characters (256 bits). The stored value is HMAC-SHA256(pepper, key), with the pepper kept separate from the DB. Lookups use the hash, so constant-time comparison is unnecessary. |
| TLS | rustls, with cert hot-reload. Upstream TLS verification is on by default, with per-deployment CA bundles. mTLS to upstreams is optional. |
| Secure defaults | No master key → management API disabled. Message logging is **off** by default. CORS is restricted to the dashboard origin. SSRF guard on media and URL fetches. Request body limit 32 MB (configurable). Security headers are set on the dashboard. |
| Config validation | The JSON Schema for `config.yaml` is validated at boot and on DB config updates. Errors report the YAML path. `llmvega config check` validates without starting the server. |
| Failure recovery | Redis down: local limiter fallback, usage WAL, auth from L1 and Postgres. Postgres down: the data plane keeps serving from cache (keys known in the last N minutes), and usage queues in Redis. Provider down: cooldowns, breakers and fallbacks. |
| Packaging | Distroless images for `llmvega` (one binary, about 30 MB) and `llmvega-dashboard` (Next.js standalone). docker-compose for dev and prod. Helm chart. Terraform modules. |

---

## 13. Testing strategy

| Layer | Tooling | What it proves |
|---|---|---|
| Unit | `cargo nextest`, `proptest` | strategies, cost maths, cache keys, limiter maths, config parsing |
| Provider adapters | recorded fixtures (`tests/fixtures/{provider}/…`), `insta` snapshots of built requests | exact request construction; response, stream and error parsing per provider |
| Provider live | `make test-live PROVIDER=x` (env-gated, never in default CI) | real auth, real streaming, real usage; recorded in `docs/provider-verification.md` |
| Contract | OpenAI, Anthropic and Gemini official SDKs (Python and JS) run against the gateway with the mock provider; OpenAPI schema validation of responses | wire compatibility |
| Integration | `testcontainers` Postgres, Redis and MinIO; mock provider with fault injection (latency, 429, 5xx, malformed stream, disconnect) | auth, routing, retries, fallbacks, cooldowns, caching, accounting |
| Tenant isolation | generated cross-identity route matrix | no cross-tenant read or write on any management route |
| Accounting | concurrent load against tight budgets and limits; Redis kill and restart; worker crash mid-batch | no double counting, bounded overshoot, WAL replay |
| Dashboard | Vitest + Testing Library (components), Playwright (workflows against the compose stack) | real CRUD flows end to end |
| Performance | k6 scenarios (non-stream, stream, embeddings) against the mock provider; criterion micro-benchmarks for hot paths | latency overhead targets and throughput per core; regressions fail CI at more than 10% |
| SDK | pytest; a capability suite covering every documented SDK workflow | SDK capabilities work end to end |
| Codecs / IR | round-trip property tests: `decode(encode(ir)) == ir` per codec; cross-format golden tests with expected lossiness reports | no silent information loss |

CI runs lint (clippy, ruff, eslint), unit, adapter, contract, integration, isolation and dashboard e2e tests on every PR. Load and live tests run nightly or on demand.

---

## 14. Architecture decision records

The table below summarises each decision: what was chosen, the main alternative rejected, and why.

| ADR | Decision | Main alternative rejected | Why |
|---|---|---|---|
| 001 | Rust core shared by gateway and Python SDK (PyO3) | Python everywhere; Go gateway + separate Python SDK | One adapter implementation with no drift; tail latency. Cost: wheel builds per platform and an async bridge. Validated by a benchmark before the adapters were built |
| 002 | Own IR with per-format codecs (§5.2) | OpenAI Chat as the pivot format | The pivot format is lossy; N+M instead of N×M translations |
| 003 | Resource-oriented `/admin/v1` API (§6a) | RPC-style action routes | Consistency, ETags, idempotency, cursor paging; no compatibility requirement |
| 004 | Permissions + scoped role bindings (§6) | Fixed role enum | Custom roles; org/team/project admin without special cases |
| 005 | Normalised access, limit and permission tables | `String[]`/JSON columns | Indexable, joinable, enforceable with FKs |
| 006 | Redis Stream + idempotent batch writer for usage | In-memory queue + periodic flush | Survives crashes and Redis outages; no double counting |
| 007 | One `usage_daily` fact table | Per-entity daily tables | One write path, one query path (`usage:query`) |
| 008 | Exact decimal money | Float | Budgets must be exact |
| 009 | Three-layer tenant isolation incl. Postgres RLS | App-level checks only | Defense in depth. Measured (`crates/lv-store/examples/rls_overhead.rs`, 8 alternating runs): a scoped single-row read +3.7%, a scoped list +6.4%, a key lookup +9.3% (+16 µs on about 175 µs). The rule set here was to confine RLS to the management plane above 5%. The data plane only reaches the database on a key-cache miss, at most once per key per TTL or after a management change; a cached request pays nothing for RLS. So RLS stays on everywhere, including those lookups, rather than adding a second privileged database role to save 16 µs on a miss. Wrapping the policy functions in `SELECT` was tried and was slower (+14%). |
| 010 | Webhooks for custom logic (plugins and guardrails); WASM dropped | Embedded Python; WASM components | No interpreter or sandbox in the gateway, and plugins in any language. Cost: a network round trip per hook, and Python users write a small service or use the SDK |
| 011 | One binary with roles (gateway / control / worker) | Separate services | Simple small deployments; independent scaling for large ones |
| 012 | Budget exhaustion → 429 | 400 | Correct semantics; handled by existing client retry logic |
| 013 | Dashboard organised around admin jobs, not a flat list of screens | One screen per database table | Each screen answers one job, such as giving a team a budget or finding why a request failed |
| 014 | Pricing catalog vendored per release, as exact decimal strings; no runtime auto-update | Scheduled remote sync at startup | Prices that affect budgets and billing must not change without review; deterministic, reproducible cost calculation per release |
| 015 | The gateway owns Responses API state and replays it (`store: false` upstream) | Provider-held state, with response IDs signed to bind them to a deployment | `previous_response_id` works on every provider, and a conversation survives failover and can move between providers. Providers keep no copy, and deletion here is complete. Costs: conversation content sits in our database, so storing is opt-in; state only a provider holds (reasoning without `encrypted_content`) is lost. Requests are not more expensive, since a provider bills chained history as input either way. |
| 016 | Teams' own models live in groups only their team can name (`team:<id>/<name>`), loaded at runtime; everything a team supplies is limited | One router per team; or a shared namespace with allow-lists | One router keeps retries, breakers and limits identical. A caller reaches such a group only through their own team's name for it, so the check is in the router and not only in admission. A team's administrator chooses where the gateway sends requests and what it presents, and adapters fall back on the gateway's environment, files and cloud role when given nothing, so credentials must be stated as plain values and addresses allow-listed. Cost: such a model has one name per team and is not health-checked |
| 017 | A scheduled rotation delivers the new secret first and commits it only once accepted | Commit, then deliver | A failure at either step leaves the old secret working. Committing first could leave a key with a secret nobody received. Cost: a receiver can hold a secret that never took effect, which the next delivery replaces. The secret travels in a signed request, so the receiver must be trusted with it; email is not offered as a channel |
| 018 | Shared key cache: encrypted entries, retired all at once by an epoch | Deleting entries on each change; or short TTLs alone | A change can affect any key, and which ones is expensive to work out. Reading the epoch with the entry takes one round trip. Encryption means write access to Redis does not let anyone mint an identity. Off by default: the in-process cache already avoids the database on most requests, and this has not been measured to help |
| 019 | Stored secrets use ChaCha20-Poly1305 with a data key per value, under named keys from config | AES-256-GCM, as first planned | Equal strength and already a dependency (idempotency), and constant-time without hardware AES. Keys are replaced by re-wrapping every value in one transaction, all or none. Keys can also come from a secret manager |

**Assumptions, and how they were checked:**
- The latency targets in §1 (≤3 ms p50, ≤10 ms p99 added). `make bench` measures them against the mock provider: about 0.09 ms added at p50 on a laptop.
- Single-round-trip Redis budget and limit checks under Redis Cluster with many scopes (§8). Measured with the Redis Cluster backend (`make backends-up`).
- PyO3 async bridging performance for high-concurrency Python SDK users. Measured with a prototype binding before the SDK was built.
