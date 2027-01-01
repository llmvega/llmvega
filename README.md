<div align="center">

<img src="docs/assets/logo.svg" width="120" height="120" alt="LLMVega Gateway: a smiling star with models orbiting it">

# LLMVega Gateway

#### One API for every model. Run it yourself.

An open-source LLM gateway in Rust: one OpenAI-compatible endpoint in front of 80+ providers,<br>
with keys, routing, budgets, guardrails and a dashboard, on your own servers.

[Website](https://gateway.llmvega.com) · [Docs](https://docs.gateway.llmvega.com) · [Quickstart](#quickstart) · [Providers](https://docs.gateway.llmvega.com/providers.html) · [Blog](https://gateway.llmvega.com/blog/) · [Releases](https://github.com/llmvega/llmvega-gateway/releases)

[![CI](https://github.com/llmvega/llmvega-gateway/actions/workflows/ci.yml/badge.svg)](https://github.com/llmvega/llmvega-gateway/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/llmvega/llmvega-gateway?color=3b4cca)](https://github.com/llmvega/llmvega-gateway/releases/latest)
[![PyPI](https://img.shields.io/pypi/v/llmvega?color=3b4cca&label=pypi)](https://pypi.org/project/llmvega/)
[![Python 3.9+](https://img.shields.io/badge/python-3.9%2B-3b4cca)](https://pypi.org/project/llmvega/)
[![License](https://img.shields.io/github/license/llmvega/llmvega-gateway)](LICENSE)
[![Built with Rust](https://img.shields.io/badge/built_with-Rust-dea584?logo=rust&logoColor=white)](https://www.rust-lang.org/)

<br>

<img src="docs/assets/dashboard.png" width="900" alt="The LLMVega Gateway dashboard: spend per day broken down by team, the request log searched for what was said, the teams and the virtual keys.">

<sub>The dashboard, with two weeks of sample traffic.</sub>

</div>

<br>

Put LLMVega Gateway between your applications and the models they call. Your code keeps the SDK it
already uses; the gateway decides which provider answers, retries and falls back when one fails,
checks every key against its budget and rate limit, records what each call cost, and keeps a log you
can search.

- **Drop-in.** The OpenAI, Anthropic and Gemini APIs, so the official SDKs work unchanged: change the base URL.
- **Fast and small.** 0.09 ms added to a call and about 25,000 requests a second from one process, in 13–36 MB of memory ([how we measured](https://gateway.llmvega.com/blog/gateway-overhead.html)).
- **Yours.** One binary and PostgreSQL on your own servers. Apache-2.0, and it sends nothing about its use to anyone.

<p align="center">
<img src="docs/assets/how-it-works.png" width="900" alt="Apps using the OpenAI, Anthropic and Google SDKs call LLMVega Gateway, which handles keys, routing, budgets, cost, guardrails, caching, logs, MCP and a dashboard, and forwards to 80+ providers such as OpenAI, Anthropic, Bedrock, Vertex AI, Mistral and Ollama.">
</p>

> [!NOTE]
> **0.1, the first release.** Everything below is built and tested. OpenAI and Anthropic have been
> verified against their live APIs; the other providers are tested against recorded and mocked
> responses ([provider verification](docs/provider-verification.md)). [FEATURES.md](FEATURES.md)
> lists what is built, area by area, and what is not built yet.

## Quickstart

### 1. Start the gateway

You need Docker and an OpenAI key. Save this as `llmvega.yaml`:

```yaml
server: {host: 0.0.0.0, port: 4000, environment: development}
auth: {master_key: "${env:LV_MASTER_KEY}"}
model_groups:
  - name: gpt-4o-mini
    deployments:
      - {provider: openai, model: gpt-4o-mini, api_key: "${env:OPENAI_API_KEY}"}
```

```sh
export LV_MASTER_KEY=sk-local-$(openssl rand -hex 16) OPENAI_API_KEY=sk-...
docker run --rm -p 4000:4000 -e LV_MASTER_KEY -e OPENAI_API_KEY \
  -v "$PWD/llmvega.yaml:/etc/llmvega/llmvega.yaml:ro" ghcr.io/llmvega/llmvega:0.1.0
```

<sup>Also as [Linux binaries](https://github.com/llmvega/llmvega-gateway/releases/latest), a [Helm chart](deploy/helm/llmvega), [Docker Compose](deploy/compose) and [Terraform for AWS and Google Cloud](deploy/terraform).</sup>

### 2. Make your first request

Any OpenAI SDK works; point it at the gateway:

```python
from openai import OpenAI

client = OpenAI(base_url="http://localhost:4000/v1", api_key="<your LV_MASTER_KEY>")
reply = client.chat.completions.create(
    model="gpt-4o-mini",
    messages=[{"role": "user", "content": "Say hello in five words."}],
)
print(reply.choices[0].message.content)
```

<sup>The same works from the [Anthropic SDK](examples/anthropic_sdk.py), [Google's Gen AI SDK](examples/gemini_sdk.py), [LLMVega's own SDK](examples/llmvega_sdk.py) (`pip install llmvega`) and plain `curl`.</sup>

### 3. Add a fallback

Add a second provider, and send requests to it when the first one fails. Put `ANTHROPIC_API_KEY`
in the environment (and add `-e ANTHROPIC_API_KEY` to `docker run`):

```yaml
model_groups:
  - name: gpt-4o-mini
    deployments:
      - {provider: openai, model: gpt-4o-mini, api_key: "${env:OPENAI_API_KEY}"}
  - name: claude
    deployments:
      - {provider: anthropic, model: claude-haiku-4-5, api_key: "${env:ANTHROPIC_API_KEY}"}
routing:
  num_retries: 2
  fallbacks:
    gpt-4o-mini: [claude]
```

When OpenAI fails, a request for `gpt-4o-mini` is retried twice and then answered by Claude, and
the `x-llmvega-fallbacks` response header says so.

### Next

This gateway runs from its configuration file alone. Add PostgreSQL for everything that is kept:
virtual keys for each application, teams, budgets, spend, request logs and the dashboard.
[Getting started](https://docs.gateway.llmvega.com/getting-started.html) walks through it, and
[examples/quickstart](examples/quickstart) starts the gateway with PostgreSQL in one command.
Moving from another gateway? `llmvega import` converts its `model_list` configuration
([migrating](https://docs.gateway.llmvega.com/migrating.html)).

## What it does

### 🔀 Routing and reliability

- **Load balancing** across deployments by weight, latency, usage, load or price.
- **Retries, cooldowns and circuit breakers**, with a time limit for a whole request.
- **Fallbacks** by error, by context window or by content policy, to another model or provider.
- **Auto-routers** that choose a model from what a prompt asks, or how hard it is.
- **Model aliases, health checks**, and routing state shared between instances through Redis.

### 🔑 Access

- **Virtual keys**, stored only as hashes, with model allow-lists, expiry and rotation.
- **Organizations, teams, projects, users and customers**, with built-in and custom roles.
- **Sign-in** with passwords, OpenID Connect single sign-on or JWTs; an audit log of every change.
- **Tenant isolation** enforced by the application and by PostgreSQL row-level security.

### 💰 Cost control

- **Cost for every request** from a maintained pricing catalog, returned in response headers.
- **Budgets and rate limits** on keys, users, teams, projects, customers, tags and providers, that hold across instances.
- **Spend reports** and CSV, JSON and FOCUS exports.

### 🛡️ Safety

- **Guardrails** before and after a call: a built-in check for personal data and secrets, or your own over a webhook.
- **Policies** that decide which guardrails apply to which team or key, and human review of flagged calls.
- **Secrets** from Vault, AWS, Google Cloud or Azure secret managers.

### 📊 Observability

- **Request logs** you can search, sent on to webhooks, OpenTelemetry, S3 or Azure, Langfuse, LangSmith or Datadog.
- **Prometheus metrics**, tracing, and alerts by email, Slack, Teams, Discord or webhook.
- **A response cache** in memory, on disk, in Redis, S3 or Azure, encrypted.

### 🧰 Tools and data

- **MCP gateway**: tool calls priced, rate-limited and guarded like model calls.
- **Versioned prompts**, vector stores with retrieval, web search tools, OCR and video.
- **Batches and files** in OpenAI's format, run on OpenAI, Azure OpenAI, Anthropic, Bedrock and Vertex AI.

### 🖥️ Dashboard, SDK and CLI

- **An admin dashboard** for keys, teams, models, spend, logs, guardrails and settings ([dashboard](https://docs.gateway.llmvega.com/dashboard.html)).
- **A Python SDK** with a typed client and a router that runs in your own process ([`sdk/python`](sdk/python)).
- **The `llmvega` CLI**, with a command for every management API operation.

## Supported providers

| | Providers |
|---|---|
| **Major labs and clouds** | OpenAI, Azure OpenAI, Anthropic, AWS Bedrock, Google Gemini, Vertex AI, Cohere, Mistral AI |
| **Fast inference** | Groq, Together AI, Fireworks AI, Cerebras, DeepInfra, and more |
| **Enterprise platforms** | Databricks, Snowflake Cortex, SAP generative AI hub, IBM watsonx.ai, Amazon SageMaker, OCI Generative AI |
| **Local and self-hosted** | Ollama, vLLM, LM Studio, llamafile, any OpenAI-compatible server |
| **Images, audio and video** | Stability AI, Black Forest Labs, fal.ai, Runway, Imagen, Deepgram, ElevenLabs, AssemblyAI, Soniox, Amazon Polly |
| **Embeddings and rerank** | Voyage, Jina, Infinity, Cohere, Bedrock, Vertex AI |
| **Your own** | Any OpenAI-compatible API as a few lines of data, or a provider you write (`custom_llm`) |

The full list, with what each supports, is on the [providers page](https://docs.gateway.llmvega.com/providers.html).

## Running it in production

| Where | How |
|---|---|
| 🐳 **Docker Compose** | [`deploy/compose`](deploy/compose): the gateway, dashboard, PostgreSQL, Valkey, Prometheus and Grafana on one machine |
| ☸️ **Kubernetes** | The Helm chart in [`deploy/helm/llmvega`](deploy/helm/llmvega) |
| ☁️ **AWS and Google Cloud** | Terraform modules on managed services, in [`deploy/terraform`](deploy/terraform) |

Upgrades roll without stopping the service ([COMPATIBILITY.md](COMPATIBILITY.md)).
[BACKUPS.md](BACKUPS.md) says what to back up and how to restore it, and
[DATA_HANDLING.md](DATA_HANDLING.md) what the gateway keeps, for how long, and how to export or
erase one person's data. [operations/](operations/README.md) is for whoever runs it: the metrics and
alerts to watch, a runbook for each alert, and how to scale. Releases are signed; the
[release page](https://github.com/llmvega/llmvega-gateway/releases/latest) says how to verify them.

## Documentation

| Page | What it covers |
|---|---|
| [Getting started](https://docs.gateway.llmvega.com/getting-started.html) | From nothing to a key for an application and a fallback between providers |
| [Concepts](https://docs.gateway.llmvega.com/concepts.html) | Model groups, keys, teams, budgets and how a request is handled |
| [Deployment](https://docs.gateway.llmvega.com/deployment.html) | Running it in production, several instances, upgrades |
| [SDK and CLI](https://docs.gateway.llmvega.com/sdk-and-cli.html) | The Python SDK and the `llmvega` command line |
| [Configuration](https://docs.gateway.llmvega.com/reference/configuration.html) | Every setting in `llmvega.yaml` |
| [Errors](https://docs.gateway.llmvega.com/reference/errors.html) | Every error code, and what to do about it |
| [Examples](examples/README.md) | Runnable examples: the SDKs, RAG, a guardrail, a plugin, a migration |

<details>
<summary><b>Repository layout</b></summary>

<br>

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

</details>

<details>
<summary><b>Building from source</b></summary>

<br>

You need Rust 1.85 or newer and PostgreSQL 15 or newer (with pgvector for vector stores).

```sh
cargo build --release -p lv-gateway
target/release/llmvega setup init           # writes llmvega.env (secrets) and a starter llmvega.yaml
# Fill in LV_DATABASE_URL and OPENAI_API_KEY in llmvega.env, then:
set -a; . ./llmvega.env; set +a
target/release/llmvega migrate
target/release/llmvega serve
```

In another terminal, with the same environment loaded, `target/release/llmvega setup owner --email you@example.com`
prints the link to choose a password. A production instance refuses to start with example or
placeholder secrets or with authentication turned off. [CONTRIBUTING.md](CONTRIBUTING.md) covers
the tests.

</details>

## No telemetry

LLMVega Gateway sends nothing about how it is used to anyone. It connects only where its
configuration says: providers, secret managers, mail, exporters and the like. The dashboard image is
built with Next.js's own build telemetry turned off.

## Contributing

Issues and pull requests are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) explains how to build and
test, and [issues labelled `good first issue`](https://github.com/llmvega/llmvega-gateway/labels/good%20first%20issue)
are a place to start. Questions and ideas go in [issues](https://github.com/llmvega/llmvega-gateway/issues).
Report a vulnerability privately, as [SECURITY.md](SECURITY.md) describes.

> [!TIP]
> If LLMVega Gateway is useful to you, a ⭐ on GitHub helps others find it.

## License

[Apache License 2.0](LICENSE). See [NOTICE](NOTICE) for third-party material.
Made by [SS360 INC.](https://llmvega.com), Toronto, Canada.
