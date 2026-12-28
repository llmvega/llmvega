# Monitoring

## Metrics

Each instance serves Prometheus metrics on `/metrics` when `metrics.enabled` is on. A scraper sends `metrics.bearer_token` as `Authorization: Bearer`, unless `metrics.public` is on, which is for when the network alone protects the endpoint. Every instance counts only what passed through it, so add the instances up in your queries.

Requests, tokens and spend can also be broken down by `key`, `team`, `project` or `organization`, listed in `metrics.labels`. Each one multiplies the number of series, so add only the ones you will graph.

### What to watch

| Question | Metric |
|---|---|
| How much traffic, and how did it end? | `llmvega_requests_total` by `model`, `provider`, `status` and `http_status` |
| What is failing? | `llmvega_request_errors_total` by `error_code` |
| How long do calls take? | `llmvega_request_duration_seconds`; for streams, `llmvega_time_to_first_token_seconds` |
| Are deployments full? | `llmvega_queue_wait_seconds`, `llmvega_deployment_in_flight`, `llmvega_deployment_requests_this_minute` |
| Which deployments are out of rotation? | `llmvega_deployment_state{state="open"}`, `llmvega_deployment_cooldown_seconds`, `llmvega_model_deployments_available` |
| What did health checks find? | `llmvega_deployment_healthy`, where health checks are turned on |
| Tokens and spend | `llmvega_tokens_total`, `llmvega_spend_total`. Spend here is for graphs; budgets and invoices use exact amounts kept in the database. |
| Retries and fallbacks | `llmvega_retries_total`, `llmvega_fallbacks_total` |
| The response cache | `llmvega_cache_requests_total` by `result`, `llmvega_cache_saved_tokens_total`, `llmvega_cache_saved_spend_total`, `llmvega_cache_errors_total` |
| Guardrails | `llmvega_guardrail_checks_total` by `result`, `llmvega_guardrail_seconds` |
| Refused before being identified | `llmvega_auth_failures_total` by `reason` |
| Can the instance reach its database and Redis? | `llmvega_service_up` and `llmvega_service_check_seconds`, by `service`: `database` or `routing_state` |
| Is usage being recorded? | `llmvega_usage_events` by `outcome` (`emitted`, `written`, `kept_on_disk`, `lost`), `llmvega_usage_queue_depth`, `llmvega_usage_wal_files` |
| Are log destinations keeping up? | `llmvega_export_events` by `outcome`, `llmvega_export_backlog` |
| A key's own budget | `llmvega_key_budget_spend` and `llmvega_key_budget_limit`, with `metrics.key_budget_gauges` and `key` in `metrics.labels` |
| Which version is running, since when? | `llmvega_build_info`, `llmvega_start_time_seconds` |

`llmvega_usage_events` and `llmvega_export_events` count since the process started, so they fall back to 0 when it restarts.

## Alerts

`deploy/compose/prometheus/alerts.yml` holds the alerts below. The compose deployment loads them into its Prometheus, which shows them on its Alerts page. To be told about them, point Prometheus at an Alertmanager of your own. Any other Prometheus can load the same file. The thresholds are starting points, to be tuned to your traffic.

| Alert | Fires when | Runbook |
|---|---|---|
| `LLMVegaDown` | An instance has not answered scrapes for 2 minutes | [An instance is down](runbooks.md#an-instance-is-down) |
| `LLMVegaDatabaseUnreachable` | An instance cannot reach the database for 2 minutes | [The database is unreachable](runbooks.md#the-database-is-unreachable) |
| `LLMVegaRoutingStateUnreachable` | An instance cannot reach Redis for 2 minutes | [Redis is unreachable](runbooks.md#redis-is-unreachable) |
| `LLMVegaHighErrorRate` | More than 5% of a model's calls fail for 10 minutes | [Calls to a model are failing](runbooks.md#calls-to-a-model-are-failing) |
| `LLMVegaNoDeploymentAvailable` | Every deployment of a model is cooling down for 2 minutes | [Calls to a model are failing](runbooks.md#calls-to-a-model-are-failing) |
| `LLMVegaDeploymentCircuitOpen` | A deployment has been out of rotation for 10 minutes | [Calls to a model are failing](runbooks.md#calls-to-a-model-are-failing) |
| `LLMVegaSlowResponses` | The slowest 5% of a model's streams wait over 10 s for their first text, for 15 minutes | [Responses are slow](runbooks.md#responses-are-slow) |
| `LLMVegaQueueing` | The slowest 5% of a model's calls wait over 5 s for a deployment, for 10 minutes | [Responses are slow](runbooks.md#responses-are-slow) |
| `LLMVegaUsageEventsLost` | An instance lost usage events | [Usage is not being recorded](runbooks.md#usage-is-not-being-recorded) |
| `LLMVegaUsageBacklog` | An instance has kept usage events on disk for 15 minutes | [Usage is not being recorded](runbooks.md#usage-is-not-being-recorded) |
| `LLMVegaExportBacklog` | A log destination is more than 10,000 records behind for 15 minutes | [A log destination falls behind](runbooks.md#a-log-destination-falls-behind) |
| `LLMVegaAuthFailures` | More than 5 requests a second are refused as unauthenticated, for 10 minutes | [Many requests are refused as unauthenticated](runbooks.md#many-requests-are-refused-as-unauthenticated) |
| `LLMVegaGuardrailFailing` | A guardrail keeps failing to answer for 10 minutes | [A guardrail is failing](runbooks.md#a-guardrail-is-failing) |
| `LLMVegaCacheErrors` | The response cache keeps failing for 15 minutes | [The cache is failing](runbooks.md#the-cache-is-failing) |

## Dashboard

The compose deployment's Grafana opens with the LLMVega dashboard, from `deploy/compose/grafana/dashboards/llmvega.json`: traffic, errors, latency, tokens, spend, retries, fallbacks and deployment health. Import the same file into any Grafana that reads the same Prometheus.

## Health endpoints

| Endpoint | Answers | Use it for |
|---|---|---|
| `GET /healthz` | `200` while the process is running | Liveness: restart the instance when it stops answering |
| `GET /readyz` | `200` when ready; `503` with `draining` while shutting down, or `routing state unavailable` when Redis cannot be reached | Readiness: whether a load balancer sends it traffic. It does not check the database; `llmvega_service_up{service="database"}` does. |
| `GET /admin/v1/deployments/health` | Each deployment's state, with an admin key | The Health page, and investigations |

`llmvega health` checks `/readyz` from the command line, for container health checks.

On shutdown an instance stops taking new connections and waits up to `server.shutdown_grace_secs` (30 by default) for calls in progress, streams included, to finish. On Kubernetes 1.30 and later, the Helm chart waits 5 seconds before stopping a pod, so that the load balancer has stopped sending it traffic first.

## Traces

With `tracing.enabled`, each request is a trace sent as OTLP over HTTP to `tracing.otlp_endpoint`, with `tracing.otlp_headers` for a collector that wants a credential. `tracing.sample_ratio` sets the share of traces kept among those that did not arrive already sampled. `tracing.propagate_upstream` sends `traceparent` on to providers, which tells them each request's trace id.

## Logs

The gateway logs to standard output. `LV_LOG` sets what is logged, as a filter such as `info` (the default) or `info,lv_gateway=debug`. `LV_LOG_FORMAT=json` writes one JSON object per line, for log collectors. [DATA_HANDLING.md](../DATA_HANDLING.md) says where request bodies can be kept.
