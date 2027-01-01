# Features

What LLMVega does, by area. Everything listed is built and covered by tests in this repository;
the [guide](guide/) ([docs.gateway.llmvega.com](https://docs.gateway.llmvega.com)) explains how to use each part.

**How it is tested.** Each feature has Rust tests (against PostgreSQL and Redis where it stores
anything), and the API is checked with the official OpenAI, Anthropic and Google SDKs. Providers are
tested against recorded and mocked responses; OpenAI and Anthropic have also been checked against
their real APIs ([provider verification](docs/provider-verification.md)). The dashboard has browser
tests, and upgrades, backups and the Helm chart have tests of their own.

## APIs

- OpenAI-compatible: chat completions, completions, embeddings, the Responses API (stored
  responses, `previous_response_id`, compaction, background responses and WebSocket mode), images,
  audio (speech, transcription, translation), moderation, rerank, files, batches, Realtime, and
  `/v1/models`.
- The Anthropic Messages API (with token counting) and the Gemini API, in front of any provider.
- Pass-through routes to a provider's own API, with its credentials kept in the gateway.
- Errors in each API's own format, with one stable code per failure.

## Providers

- Native adapters: OpenAI, Anthropic, Azure OpenAI, AWS Bedrock, Google Gemini and Vertex AI, Cohere,
  Ollama, Replicate, Databricks, Snowflake Cortex, SAP generative AI hub, IBM watsonx.ai,
  Amazon SageMaker and OCI Generative AI.
- Image and audio providers in OpenAI's shapes: Stability AI, Black Forest Labs, fal.ai, Runway,
  Recraft, Imagen, Bedrock image models, Deepgram, ElevenLabs, AssemblyAI, Soniox, Amazon Polly and
  Gemini speech.
- About 55 OpenAI-compatible providers (Mistral among them) defined as data in `config/providers.toml`, and providers of
  your own (`custom_llm`, which the Python SDK can serve).

## Routing

- Load balancing by weight, latency, usage, load or price; region limits.
- Retries, cooldowns and circuit breakers; fallbacks by error, context window or content policy; a
  time limit for a whole request.
- Model aliases, wildcard model groups, health checks, and auto-routers that choose a model by what
  a prompt asks or how hard it is.
- Made-up answers and failures for testing; routing state shared between instances through Redis.

## Access

- Virtual keys, stored only as hashes, with model allow-lists, expiry, rotation and per-key limits.
- Organizations, teams, projects, users and customers; built-in and custom roles.
- Sign-in with a password, OpenID Connect or JWT; invitations; an audit log.
- Tenant isolation enforced by the application and by PostgreSQL row-level security.

## Spend

- A pricing catalog, reviewed and shipped with each release, plus prices set at run time, discounts
  and margins.
- Cost per request, counted once even across instances and restarts.
- Budgets and rate limits for keys, users, teams, organizations, providers and deployments, holding
  across instances.
- Spend reports, and CSV, JSON and FOCUS exports.

## Safety and operations

- Guardrails, built in (secrets, personal data, keywords and tool lists) or your own over a webhook,
  on requests, answers and MCP tool calls; plugins at points a request passes through.
- An encrypted response cache in memory, Redis, files, S3 or Azure Blob Storage.
- Request logs to webhooks, OpenTelemetry, S3, Azure, Langfuse, LangSmith and Datadog; Prometheus
  metrics and tracing.
- Alerts by email, Slack, Teams, Discord and JSON webhooks.
- Secrets from HashiCorp Vault, AWS, Google Cloud or Azure secret managers.
- Drain and readiness for rolling upgrades, a read replica, and IAM sign-in to Amazon RDS.

## Tools and data

- An MCP gateway: tool calls priced, rate-limited and checked by guardrails as model calls are.
- Versioned prompts, vector stores with retrieval (pgvector), web search tools, OCR and video.

## Dashboard, SDK and CLI

- An admin dashboard for keys, teams, budgets, models, logs, guardrails, tools and settings.
- A Python SDK (`llmvega`): a client for the gateway, and a router that runs in your own process.
- The `llmvega` command line, with a command for every management API operation.

## Deployment

- One Rust binary, with PostgreSQL, and Redis for running several instances.
- Docker images, Docker Compose files, a Helm chart, and Terraform modules for AWS and Google Cloud.

## Not built yet

- A semantic cache (only exact matches are served from the cache).
- SAML sign-in (OpenID Connect covers the major identity providers).
- Agent runtimes as providers, and agent features such as memory, skills and workflows.
- Prompt compression.
- A hosted service: LLMVega is self-hosted software.
