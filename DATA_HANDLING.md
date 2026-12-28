# Data handling

What LLMVega keeps, where, and for how long; how to export or erase one person's or one organization's data; and what leaves the gateway. Each setting named here is in the configuration file and is described in the configuration reference.

LLMVega runs on your own servers. Nothing it keeps is sent to its authors, and there is no usage reporting, update check or other call home.

## What is kept, and where

Everything durable is in your PostgreSQL database. Redis, when configured, holds only counters, short-lived queues and, optionally, the response cache.

| What | Kept by default? | Where | How long |
|---|---|---|---|
| A request's record: when, which model and deployment, tokens, cost, status, key, person, team, project, organization, end user, session, tags, client address | Yes | `request_logs`, one partition per day | `usage.log_retention_days` (90). Old partitions are dropped whole. |
| Daily totals: tokens, requests, spend, by key, person, team, project, organization, end user and tag | Yes | `usage_daily` | Indefinitely, or `usage.daily_retention_days` |
| What was asked and answered (request and response bodies) | **No**. Turned on with `usage.store_bodies`, or for one key or team with `store_bodies: on`. `off` on a key or its team always wins. | The request's record | As long as the record, or less with `usage.body_retention_days`. Cut short past `usage.body_max_bytes`. |
| The error message of a failed request | **No**. Turned on with `usage.store_error_messages`, because a provider's error can quote the prompt. | The request's record | As long as the record |
| Stored responses (the Responses API's `previous_response_id`) | **No**. Turned on with `responses.store`; a client can still send `store: false`. | `stored_responses` | `responses.retention_days` (30) |
| Uploaded files, batches and their results | Only when a client uploads them | `managed_files`, `managed_batches` | `files.retention_days` (30) |
| Vector stores and their files | Only when someone makes one | `vector_stores`, `vector_store_files`, `vector_store_chunks` | Until deleted |
| Prompts | Only when someone saves one | `prompts`, `prompt_versions` | Until deleted |
| Exports (usage, requests, FOCUS costs) | Only when someone asks for one; never with bodies | `exports` | 7 days |
| Cached responses | **No**. Turned on with `cache.enabled`. | Memory, disk, Redis, S3 or Azure Blob, as `cache.backend` says | `cache.ttl_secs` (3600), never more than `cache.max_ttl_secs` |
| People: email, name, password hash (Argon2id), sign-in identities, sessions, invitations | When people are added | `users`, `user_identities`, `sessions`, `invitations` | Until deleted; sessions and invitations expire |
| Virtual keys: an HMAC-SHA256 of the key (with `auth.key_pepper`), never the key itself | When keys are made | `api_keys` | Until deleted |
| Provider credentials and other secrets set from the dashboard or the API | When someone saves them | Sealed with the keys in `secrets.keys`, which stay outside the database | Until deleted |
| The audit log: who changed what, with the values before and after | Yes | `audit_log` | Until `llmvega purge-audit` removes entries, which always keeps at least 30 days |

Some data never reaches the record at all:

- **Secrets.** Secret-looking fields are taken out of stored bodies, audit entries and error messages before they are written: passwords, tokens, API keys, credentials and cookies. `usage.redact_fields` and `audit.redact_fields` add more.
- **Masked content.** Guardrails set to mask, including those that only change what is logged, change what is stored.
- **Requests that opt out.** With `usage.allow_no_log`, a request that sends `x-llmvega-no-log` or `metadata.no_log` keeps neither its bodies nor its error message. Its usage and cost are still recorded.
- **Unencrypted bodies.** Stored bodies are kept as written, so anyone who can read the database can read them. This is why storing them is off by default.

The response cache keeps tenants apart. Each cached answer is filed under who asked, so an answer cached for one key is never served to a caller outside that key's scope.

## Exporting one person's or organization's data

- **Their requests.** `POST /admin/v1/exports` with `"kind": "requests"` and a filter such as `{"user_id": "…"}`, `{"organization_id": "…"}`, `{"key_id": "…"}` or `{"end_user": "…"}` returns their request records as CSV or JSON. Stored bodies are never exported. Read them one request at a time with `GET /admin/v1/requests/{id}`, which needs `requests.bodies:read`.
- **Their usage and spend.** `POST /admin/v1/exports` with `"kind": "usage"`, or `POST /admin/v1/usage:query`, with the same filters.
- **Their account.** `GET /admin/v1/users/{id}`, their keys with `GET /admin/v1/keys?user_id=`, and the audit log of their changes with `GET /admin/v1/audit?actor_id=`.

## Erasing one person's or organization's data

- **Requests.** `POST /admin/v1/requests:erase` names whose requests to erase. Give at least one of `key_id`, `user_id`, `organization_id` or `end_user`, and optionally `from` and `to`. It removes:
  - their request records, with any stored bodies and error messages;
  - responses stored for that key, person or organization;
  - an end user's own daily totals.

  Other daily totals stay, because they hold counts and money and no content. The call needs the `requests:delete` permission, which the built-in admin role holds, and reaches only the organizations, teams and projects the caller's grants cover. It answers with how many of each it removed, records the erasure in the audit log, and cannot be undone.
- **A person.** First erase their requests, then delete their keys, then delete them with `DELETE /admin/v1/users/{id}`.
- **An organization.** First erase its requests, then delete its teams, projects and keys, then the organization.
- **Files, vector stores, prompts and stored responses.** These can also be deleted one at a time through their own APIs.
- **The audit log.** It is the record of who did what, so it is not erased per person. Entries older than the period you keep are removed with `llmvega purge-audit --older-than-days N`.
- **Backups and other systems.** Erasing removes data from the live database only. It does not reach backups, which follow your backup retention (see [BACKUPS.md](BACKUPS.md)). It does not reach data already sent to log destinations or exporters either. Remove it there too.

## What leaves the gateway

Every one of these is off until you configure it.

| Where | What is sent | Turned on by |
|---|---|---|
| The model providers you configure | The request, as the client sent it after guardrails, and the provider's credentials | Each deployment in `model_groups`, or added from the dashboard |
| Guardrail services (moderation APIs, PII detectors, webhooks of your own) | The text the guardrail checks | Each guardrail, and where it is attached |
| Log destinations: webhooks, OpenTelemetry, S3, Azure Blob, Langfuse, LangSmith, Datadog | The request's record. Bodies go only with `include_bodies` and only when they were stored. `redact_identities` leaves out keys, people, end users and client addresses. | `exports.destinations`, or set up by an organization or team within `exports.allowed_destinations` |
| Traces (OTLP) and metrics (`/metrics`, read by your Prometheus) | Timings, models, deployments, status codes and counts, never what was said | `tracing`, `metrics` |
| Alerts by email and webhook | The alert: which budget, limit or deployment, and the figures | `alerts`, `email` |
| Secret managers and KMS (Vault, AWS, Google Cloud, Azure, CyberArk) | Requests to read or write the secrets named in your configuration | `secret_managers` |
| Search services and plugin webhooks | The query or call the request makes | `search_tools`, `plugins` |

## Telemetry

None. LLMVega does not report usage, errors or anything else to its authors, and it never checks for updates. Prometheus metrics and OpenTelemetry traces go only where you point them.
