# Changelog

Every release's changes, newest first. Versions follow [semantic versioning](https://semver.org);
[COMPATIBILITY.md](COMPATIBILITY.md) says what counts as a breaking change and how upgrades work.

## Unreleased

- Datadog exports add `cost_amount`, the request's cost as a number, so a measure facet can sum and
  graph it. `cost` stays the exact decimal string.

## 0.1.0 — 2026-12-28

The first release.

### The gateway

- OpenAI's APIs: chat completions, completions, the Responses API (stored and in the background),
  embeddings, images, audio, moderations, files, batches, the Realtime API and video.
- Anthropic's Messages API and Google's Gemini API, each answered by any provider: callers keep
  their SDK and change its address.
- Rerank, OCR, web search, vector stores and retrieval, and an MCP gateway at `/mcp` whose tool
  calls are metered, priced, rate-limited and guarded like model calls.
- Pass-through routes to each provider's own API.
- Providers: OpenAI, Azure, Anthropic, Google (Gemini and Vertex AI), AWS Bedrock and SageMaker,
  the enterprise clouds, image and audio providers, the OpenAI-compatible providers, and providers
  of your own. See [the providers page](guide/providers.md).

### Routing

- Model groups with several deployments, chosen at random by weight, in turn, by the fewest
  requests in flight, the fastest lately, the fewest tokens this minute or the lowest price, and
  narrowed by the request's tags; retries, cooldowns, fallback groups, and auto-routers that choose
  a model from what the request asks.
- Aliases, wildcard groups, time limits per call and per request, and overload protection.
- Changes to routing apply on every instance without a restart.

### Keys, people and access

- Virtual keys with model lists, budgets, rate limits, expiry and scheduled rotation, belonging to
  users, teams, projects or organizations; end customers with budgets and limits of their own.
- Roles for the whole instance, an organization, a team or a project, and custom roles; access
  groups of models and MCP servers.
- Dashboard sign-in with passwords or OpenID Connect single sign-on, with group-to-role mappings;
  JWTs, token introspection and trusted proxy headers for callers.
- Row-level security in the database, and an audit log of every change.

### Spend and limits

- Exact cost of every request from a price catalog, with discounts and margins; the cost of each
  part in response headers.
- Budgets and rate limits for keys, people, teams, projects, organizations, customers, tags,
  providers, deployments and access groups, kept across instances with Redis.
- Usage reports by any of these, and FOCUS cost exports.

### Observability and safety

- A request log searchable by what was said, Prometheus metrics, OpenTelemetry traces and error
  reports.
- Log destinations: webhooks, OpenTelemetry, S3, Azure storage, Langfuse, LangSmith and Datadog.
- Alerts by email, Slack, Teams, Discord and webhooks.
- Guardrails, built in and third party, gathered into versioned policies; a guardrail can mask
  what is kept rather than refuse the request.
- An exact-match response cache, in memory, Redis or object storage.
- Retention schedules, and erasing one key's, person's, organization's or end user's requests.

### Running it

- One binary, `llmvega`, which serves the gateway, applies migrations, checks a configuration
  without changing anything, and is the command line for every management API operation.
- The dashboard, a separate server for managing the gateway in a browser.
- A Python SDK, with the gateway's router and provider adapters built in.
- Docker images, a Compose stack, a Helm chart and Terraform modules for AWS and Google Cloud.
- Secrets from environment variables, files, and AWS, Google, Azure, HashiCorp Vault, CyberArk
  Conjur or a manager of your own; database sign-in with AWS IAM; a read replica for reports.
- Draining an instance, readiness checks, backups, restores and upgrades, each tested.
