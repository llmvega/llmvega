# LLMVega guide

The documentation for people running LLMVega and building on it. It is kept with the code, so each
release's guide describes that release.

## Using it

- [Getting started](getting-started.md): from a build to a gateway answering OpenAI's SDK, a key for an
  application, a fallback from OpenAI to Claude, and an owner for the dashboard. Tested step by step.
- [Concepts](concepts.md): model groups and routing, keys and who they belong to, which models a
  key may use, budgets, rate limits, guardrails, caching and the request log.
- [Moving from another gateway](migrating.md): converting the configuration, keeping old keys working
  meanwhile, and moving applications one at a time.
- [Deploying](deployment.md): what a deployment needs, Docker Compose, Kubernetes and the clouds,
  the database's settings, health checks, draining and more instances.
- [The SDK and the command line](sdk-and-cli.md): the SDKs applications already use, LLMVega's
  Python SDK, and the `llmvega` command line.
- [The dashboard](dashboard.md): running it, signing in, what each person sees, and every page.
- [Tracing in Langfuse](langfuse.md): sending every request to Langfuse as a trace, with usage, cost,
  user and session, and optionally prompts and completions.
- [Tracing in LangSmith](langsmith.md): every request as a LangSmith run, with usage, cost, tags,
  user and session.
- [Request logs in Datadog](datadog.md): every request as a structured Datadog log entry, with no
  Agent needed.
- [Troubleshooting](troubleshooting.md): finding a call by its id, a gateway that will not start,
  and calls refused or failing.
- [Providers](providers.md): every provider, how each signs in, and which have been checked
  against their real APIs.

## Reference

- [Configuration](reference/configuration.md): every setting `llmvega.yaml` accepts, written from the
  code. `llmvega config-schema` prints the same as a JSON Schema, for editors.
- [Errors](reference/errors.md): every error code, its HTTP status, its shape in the OpenAI, Anthropic
  and Gemini APIs, and whether the router retries it or falls back. Written from the code.
- [OpenAI-compatible providers](reference/openai-compatible-providers.md): the providers that share
  OpenAI's adapter, with their addresses and keys. Written from the code.

## Elsewhere in the repository

- [examples/](../examples/README.md): a Docker Compose quickstart and runnable examples.
- [operations/](../operations/README.md): monitoring, alerts, runbooks and scaling.
- [DATA_HANDLING.md](../DATA_HANDLING.md), [SECURITY.md](../SECURITY.md), [BACKUPS.md](../BACKUPS.md) and
  [COMPATIBILITY.md](../COMPATIBILITY.md).
