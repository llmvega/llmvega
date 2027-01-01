# LLMVega Gateway

[Website](https://gateway.llmvega.com) · [Documentation](https://docs.gateway.llmvega.com) · [Releases](https://github.com/llmvega/llmvega-gateway/releases)

LLMVega is an LLM gateway you run yourself. One OpenAI-compatible endpoint (plus Anthropic- and
Gemini-compatible ones) in front of many model providers, with routing and fallbacks, virtual keys,
teams and organizations, exact spend tracking, budgets and rate limits, guardrails, caching, logging,
an admin dashboard, a Python SDK and a CLI. It is a single Rust binary backed by PostgreSQL, with
Redis for running several instances.

> **Status: 0.1, the first release.** Everything listed below is built and tested. Only OpenAI and
> Anthropic have been verified against their real APIs; every
> other provider is tested against recorded and mocked responses
> ([provider verification](docs/provider-verification.md)). [FEATURES.md](FEATURES.md) lists
> what it does by area, and what is not built yet.

## What it does

- **One API for many providers.** OpenAI-compatible chat, completions, embeddings, Responses (including
  stored responses and WebSocket mode), images, audio, rerank, moderation, files and batches; the
  Anthropic Messages API and the Gemini API in front of any provider. Existing OpenAI, Anthropic and
  Gemini SDKs work unchanged. Native adapters for OpenAI, Anthropic, Azure OpenAI, AWS Bedrock, Google
  Gemini and Vertex AI, Cohere, Ollama and Replicate, the enterprise clouds (Databricks, Snowflake
  Cortex, SAP generative AI hub, IBM watsonx.ai, Amazon SageMaker and OCI Generative AI), image and
  audio providers in OpenAI's shapes (Stability AI, Black Forest Labs, fal.ai, Runway, Imagen, Bedrock
  image models, Deepgram, ElevenLabs, AssemblyAI, Soniox, Amazon Polly, Gemini speech), embeddings
  and rerank on Bedrock and Vertex AI, OpenAI-format batches run on OpenAI, Azure OpenAI,
  Anthropic, Bedrock and Vertex AI, plus OpenAI-compatible providers defined as data in
  `config/providers.toml` (about 55, Voyage, Jina and Infinity among them, with their rerank endpoints),
  and providers of your own (`custom_llm`, which the Python SDK can serve).
- **Routing.** Load balancing by weight, latency, usage, load or price; retries, cooldowns and
  circuit breakers; fallbacks by error, context window or content policy; a time limit for a whole
  request; model aliases; health checks; auto-routers that choose a model by what a prompt asks or
  how hard it is; made-up answers and failures for testing; state shared between instances through
  Redis.
- **Access.** Virtual keys (stored only as hashes) with model allow-lists, expiry and rotation;
  organizations, teams, projects, users and customers; built-in and custom roles; password, OpenID
  Connect and JWT sign-in; an audit log; tenant isolation enforced by the application and by
  PostgreSQL row-level security.
- **Spend.** A pricing catalog, cost per request, budgets and rate limits that hold across
  instances, spend reports, and CSV, JSON and FOCUS exports.
- **Safety and operations.** Guardrails (built in, or your own over a webhook), plugins, an encrypted
  response cache, request logs to webhooks, OpenTelemetry, S3 or Azure, Prometheus metrics, tracing,
  alerts by email or Slack, Teams, Discord and JSON webhooks, and secrets from Vault, AWS, Google or Azure secret managers.
- **Tools and data.** An MCP gateway (tool calls priced, rate-limited and guarded like model
  calls), versioned prompts, vector stores with retrieval, web search
  tools, OCR and video.
- **Dashboard, SDK and CLI.** An admin dashboard (`dashboard/`), a Python SDK (`sdk/python`), and the
  `llmvega` CLI with a command for every management API operation.

## Quickstart

You need PostgreSQL 15 or newer (with pgvector for vector stores) and a provider key.

```sh
cargo build --release -p lv-gateway
target/release/llmvega setup init           # writes llmvega.env (secrets) and a starter llmvega.yaml
# Fill in LV_DATABASE_URL and OPENAI_API_KEY in llmvega.env, then:
set -a; . ./llmvega.env; set +a
target/release/llmvega migrate
target/release/llmvega serve
```

In another terminal, with the same environment loaded:

```sh
target/release/llmvega setup owner --email you@example.com   # prints the link to choose a password
curl localhost:4000/v1/chat/completions -H "Authorization: Bearer $LV_MASTER_KEY" \
  -H 'content-type: application/json' \
  -d '{"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "Hello"}]}'
```

Point any OpenAI SDK's `base_url` at `http://localhost:4000/v1`. Make keys for applications from the
dashboard or the CLI (`llmvega keys create --name my-app`), and once an owner can sign in, remove
`master_key` from the configuration.

A production instance refuses to start with example or placeholder secrets or with authentication
turned off. For a local instance with throwaway values, set `server: {environment: development}`.

`llmvega import other.yaml -o llmvega.yaml` converts another gateway's `model_list` configuration
and names whatever it could not convert.

## Running it in production

- **Docker Compose:** [`deploy/compose`](deploy/compose) runs the gateway, dashboard, PostgreSQL,
  Valkey, Prometheus and Grafana on one machine.
- **Kubernetes:** the Helm chart in [`deploy/helm/llmvega`](deploy/helm/llmvega).
- **AWS and Google Cloud:** Terraform modules on managed services, in
  [`deploy/terraform`](deploy/terraform).

Upgrades roll without stopping the service ([COMPATIBILITY.md](COMPATIBILITY.md)), and
[BACKUPS.md](BACKUPS.md) says what to back up and how to restore it. [DATA_HANDLING.md](DATA_HANDLING.md)
says what LLMVega keeps, for how long, how to export or erase one person's data, and what leaves the gateway.
[operations/](operations/README.md) is for whoever runs it: the metrics and alerts to watch, a runbook
for each alert, and how to scale.
[examples/](examples/README.md) has a Docker Compose quickstart and runnable examples: the OpenAI, Anthropic and
Gemini SDKs, the LLMVega SDK, RAG with a vector store, a guardrail and a plugin service, and a migration.
[guide/](guide/README.md) holds the documentation: [Getting started](guide/getting-started.md) goes from here to a
key for an application and a fallback between providers, and the reference covers every setting and error.

## Repository layout

| Path | Contents |
|---|---|
| `crates/lv-types` | Internal representation, error taxonomy, OpenAI wire codec |
| `crates/lv-http` | Shared HTTP client, SSE decoder |
| `crates/lv-providers` | Provider adapters and the provider registry |
| `crates/lv-config` | `llmvega.yaml` schema, `${env:…}` and `${secret:…}` references, validation |
| `crates/lv-router` | Deployment selection, retries, cooldowns, fallbacks |
| `crates/lv-core` | Engine shared by the gateway and the Python SDK |
| `crates/lv-store` | PostgreSQL store (migrations in `migrations/`) |
| `crates/lv-pricing` | Price catalog and cost calculation |
| `crates/lv-cache` | Response cache backends |
| `crates/lv-guardrails` | Guardrails and the guardrail webhook contract |
| `crates/lv-observability` | Request log events, exporters and their delivery |
| `crates/lv-secrets` | Secret managers |
| `crates/lv-py` | The Python SDK's Rust core |
| `crates/lv-gateway` | HTTP server, `/admin/v1` management API and the `llmvega` CLI |
| `dashboard/` | Admin dashboard (Next.js) |
| `sdk/python` | Python SDK |
| `tools/mock-provider` | Deterministic provider mock with fault injection, used by the tests |
| `tests/contract` | Contract tests with the official OpenAI, Anthropic and Google GenAI SDKs |
| `config/` | `providers.toml`, the pricing catalog, an example config |
| `deploy/` | Docker Compose stacks, the Helm chart and the Terraform modules |
| `scripts/` | Release, backup and test scripts |

## No telemetry

LLMVega sends nothing about how it is used to anyone. It connects only where its configuration
says: providers, secret managers, mail, exporters and the like. The dashboard image is built with
Next.js's own build telemetry turned off.

## Contributing and security

See [CONTRIBUTING.md](CONTRIBUTING.md) for building and testing, and [SECURITY.md](SECURITY.md) for
reporting a vulnerability. LLMVega is licensed under the [Apache License 2.0](LICENSE); see
[NOTICE](NOTICE) for third-party material.
