# Request logs in Datadog

LLMVega can send every request it handles to [Datadog Logs](https://www.datadoghq.com/product/log-management/)
as a structured log entry, with no Datadog Agent needed. Each entry carries the request's model,
provider, tokens, cost, duration, outcome, end user and tags as attributes you can search, facet and
graph.

For the gateway's own metrics (request rates, latencies, errors), scrape its Prometheus endpoint,
`/metrics`; see [operations/monitoring.md](../operations/monitoring.md).

## Before you start

- A gateway with a database. Requests are exported once they are on the record, so
  `exports.destinations` needs `database` set; `llmvega check` says so if it is missing.
- A Datadog API key (Organization Settings, API Keys).

## Setting it up

1. Give the gateway the key as an environment variable:

   ```bash
   export DD_API_KEY="..."
   ```

2. Add Datadog as an export destination in `llmvega.yaml`:

   ```yaml
   exports:
     destinations:
       - name: datadog
         kind: datadog
         datadog:
           api_key: "${env:DD_API_KEY}"
           site: "datadoghq.com"
           tags: ["env:prod"]
   ```

   `site` is your Datadog site: `datadoghq.com` (the default), `datadoghq.eu`, `us3.datadoghq.com`,
   `us5.datadoghq.com`, `ap1.datadoghq.com` or `ddog-gov.com`. To send through a Datadog Agent or
   Observability Pipelines worker instead, set `endpoint` to its address.

3. Check the configuration, then restart the gateway:

   ```bash
   llmvega check --config llmvega.yaml
   ```

4. Send a request:

   ```bash
   curl http://localhost:4000/v1/chat/completions \
     -H "Authorization: Bearer $LLMVEGA_API_KEY" \
     -H "Content-Type: application/json" \
     -H "x-llmvega-end-user-id: user-7" \
     -H "x-llmvega-tags: docs-demo" \
     -d '{"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "Hello"}]}'
   ```

5. In Datadog's Log Explorer, search `source:llmvega`. Entries arrive within a few seconds.

## What Datadog receives

Each entry looks like this in the Log Explorer:

- **Message:** `chat gpt-4o-mini success in 254 ms`
- **Source and service:** `source:llmvega`, and `service:llmvega` unless `service` is set.
- **Status:** `info`, or `error` when the request failed.
- **Tags:** the destination's `tags`, then `call_type`, `model`, `provider`, `status`, and one
  `request_tag:<tag>` for each of the request's own tags.
- **Attributes:** the whole request log entry, including:

| Attribute | What it is |
|---|---|
| `@model.requested`, `@model.upstream`, `@model.provider`, `@model.deployment` | The model asked for, the one the provider ran, and where it went |
| `@usage.prompt_tokens`, `@usage.completion_tokens`, `@usage.total_tokens` | Tokens, with cached and reasoning tokens alongside |
| `@cost_amount` | What the gateway charged, as a number you can sum and graph (after 0.1.0) |
| `@cost`, `@cost_breakdown` | The same cost as an exact decimal string, and its parts |
| `@duration_ms` | How long the request took |
| `@outcome`, `@http_status`, `@attempts`, `@fallbacks`, `@cache.hit` | How it went |
| `@attribution.end_user`, `@attribution.session_id`, `@attribution.tags` | Who it was for |
| `@request_id` | The id to look the request up by in LLMVega |

To graph cost, tokens or durations, create a measure facet on the attribute, such as `@cost_amount`,
`@usage.total_tokens` or `@duration_ms`.

Entries are sent in batches of up to 1,000 and retried if Datadog is unreachable.

## Prompts and completions

Only usage and metadata go by default. To add what was asked and answered, keep bodies and include
them in the destination:

```yaml
usage:
  store_bodies: true

exports:
  destinations:
    - name: datadog
      kind: datadog
      include_bodies: true
      datadog:
        api_key: "${env:DD_API_KEY}"
```

`store_bodies` keeps conversations in the gateway's database too; see
[DATA_HANDLING.md](../DATA_HANDLING.md) before turning it on. Set `redact_identities: true` on the
destination to leave out key, user and end-user identifiers and the client's address.

## Per team

Teams and organizations can have their own Datadog destination, added through the management API.
Their addresses must start with one of `exports.allowed_destinations`. See
[`exports`](reference/configuration.md#exports) for every setting.
