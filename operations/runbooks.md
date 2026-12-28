# Runbooks

What to do when an alert in [monitoring.md](monitoring.md) fires, and how to carry out routine operations. Each section says how to confirm the problem, what usually causes it, and what to do.

The management commands below can be run as `llmvega <command>` against a running gateway, after `llmvega login`, or as plain HTTP calls to `/admin/v1`. `llmvega commands` lists them all.

## Incidents

### An instance is down

**Confirm.** Prometheus shows `up{job="llmvega"} == 0` for the instance, and `GET /healthz` on it does not answer.

**Usual causes.**
- The process exited at startup because of the configuration. `llmvega check -c llmvega.yaml` prints what is wrong. A production instance (`server.environment: production`) refuses example or placeholder secrets.
- A secret manager reference could not be read. The startup log names the reference and the manager.
- The container ran out of memory.

**Do.**
1. Read the last lines of the instance's log.
2. Fix the configuration, or the secret it could not read, and start the instance again.
3. The other instances keep serving meanwhile. If none is left, see [scaling.md](scaling.md#rolling-out-a-new-version) about rolling back to the previous version.

### The database is unreachable

**Confirm.** `llmvega_service_up{service="database"} == 0`, and the log shows connection errors.

**What still works.**
- Model calls with keys already in each instance's cache, and with the master key.
- New keys are not found, and changes made from the dashboard cannot be saved.
- Usage events wait in the Redis stream, or in `usage.wal_dir` without Redis. They are written once the database is back. Watch `llmvega_usage_wal_files`, which falls back to 0 once they are written.

**Do.**
1. Restore the database: restart it, fail over to the replica, or free disk space.
2. Check that `llmvega_usage_events{outcome="lost"}` did not rise.
3. If the database must be restored from a backup, follow [BACKUPS.md](../BACKUPS.md).

### Redis is unreachable

**Confirm.** `llmvega_service_up{service="routing_state"} == 0`, and `/readyz` answers `503` with `routing state unavailable`.

**What still works.**
- Rate limits follow `rate_limits.on_redis_down` (see [scaling.md](scaling.md#when-redis-is-down)).
- Budget checks and routing fall back to each instance's own counts.
- A shared response cache in Redis misses, so requests go to the providers.

**Do.**
1. Restore Redis, or fail over to its replica.
2. If your load balancer takes instances out of rotation on readiness, every instance may be out at once. To keep serving meanwhile, send traffic to them on `/healthz` until Redis is back.

### Calls to a model are failing

**Confirm.** Look at the failures by code: `sum by (error_code, provider) (rate(llmvega_request_errors_total{model="…"}[5m]))`. The Health page, or `GET /admin/v1/deployments/health`, shows each deployment's state.

**Usual causes, by error code.** The codes are those of the [error reference](../guide/reference/errors.md), whichever API the call came in on.
- `rate_limited` with a `provider`: the provider's own quota is used up. Add a deployment, raise the quota, or set a fallback group (`routing.fallbacks`).
- `authentication_failed` or `permission_denied` with a `provider`: the credential has expired, been revoked, or lacks access to the model. Update it on the Credentials page, or in the secret manager it is read from. Every model that shares a saved credential follows it.
- `timeout` or connection errors: the provider is down or slow. Deployments that keep failing cool down and are taken out of rotation by themselves (`llmvega_deployment_state{state="open"}`), and come back when a test call succeeds.
- `budget_exceeded`, or `rate_limited` with `provider="none"`: LLMVega's own budget or limit refused the call, and nothing reached the provider. See [A budget or limit is refusing requests](#a-budget-or-limit-is-refusing-requests).

**Do.**
1. Run `POST /admin/v1/deployments/health:check` to test every deployment now, rather than waiting for the next check.
2. To stop sending traffic to a model added from the dashboard while you investigate, block it with `POST /admin/v1/stored_models/{id}:block`. For the configuration file's deployments, remove them from the file and reload.
3. If every deployment of a group is cooling down (`LLMVegaNoDeploymentAvailable`), callers get errors until one recovers or a fallback group takes the calls.

### Responses are slow

**Confirm.** Compare time to first token (`llmvega_time_to_first_token_seconds`) with the time calls spend waiting for a deployment with room (`llmvega_queue_wait_seconds`).

**Usual causes.**
- **The provider is slow.** Time to first token is high, but the queue wait is low. Routing with `routing.strategy: latency-based` moves traffic to the faster deployments.
- **Deployments are full.** The queue wait is high. Deployments' `rpm`, `tpm` or `max_parallel` limits are reached. Add deployments, or raise the limits if the provider allows it.
- **A guardrail is slow.** Look at `llmvega_guardrail_seconds`. Run slow guardrails alongside the call rather than before it, where their kind allows.
- **The instance is busy.** CPU is high. Add instances.

### Usage is not being recorded

**Confirm.** `llmvega_usage_events{outcome="lost"}` rose, `llmvega_usage_wal_files` stays above 0, or new requests do not appear on the Logs page.

**Do.**
1. Check that the database is reachable ([above](#the-database-is-unreachable)).
2. Check that `usage.wal_dir` is on a disk that is not full and that the process can write to.
3. Events from a crashed instance are taken over by another after `usage.claim_after_secs`, when Redis is used. Without Redis, start the instance again on the same disk and it sends what it kept.
4. Lost events mean those requests are missing from spend and logs. The providers' own invoices are the record for that period.

### A log destination falls behind

**Confirm.** `llmvega_export_backlog{destination="…"}` keeps growing, or `llmvega_export_events{outcome="dead_lettered"}` rises. The Log destinations page shows each destination's last error.

**Do.**
1. Test the destination with `POST /admin/v1/log_destinations/{id}/test`, or from its page.
2. Fix its address or credentials.
3. Records wait to be sent up to `exports.max_backlog` (1,000,000 by default). Past that, the oldest are dropped. Raise it for a long outage of the destination, if Redis has the room.

### Many requests are refused as unauthenticated

**Confirm.** `sum by (reason) (rate(llmvega_auth_failures_total[5m]))`.

**Usual causes.**
- A client is using a deleted, expired or blocked key, after a rotation that missed one of its copies.
- Someone is guessing keys. Sign-ins are throttled, but requests with wrong keys are only refused, so block the sending address at the load balancer.

**Do.** The audit log shows when the key was rotated, blocked or deleted, and by whom.

### A guardrail is failing

**Confirm.** `llmvega_guardrail_checks_total{result="failed"}` for that guardrail.

**Do.**
1. Check the guardrail service it calls: its address, its credentials, and whether it is up.
2. What a failure does is set on the guardrail. It either lets the request through or refuses it. Change that on the Guardrails page if the outage will be long.

### The cache is failing

**Confirm.** `llmvega_cache_errors_total` rises by `kind`. `GET /admin/v1/cache/redis/info` shows the Redis cache's state.

**Do.** A failing cache counts as a miss, so requests still reach the providers and nothing breaks except the savings. Fix the backend: Redis memory, or the bucket's credentials. To turn the cache off meanwhile, change the setting on the Caching page.

### A budget or limit is refusing requests

**Confirm.** Callers get `429` (or the status set in `budgets.exceeded_status`) with an error that names the budget or limit. The Budgets and Rate limits pages show what each has used.

**Do.**
1. Raise the budget on its page. A budget's window starts again by itself at the end of its period.
2. Raise the limit on its page, or remove it.
3. Changes apply to every instance from the next request.

## Routine operations

### Rotating a virtual key

Run `POST /admin/v1/keys/{id}:rotate` with `{"grace_period_secs": …}`. The old secret keeps working until the grace period ends, which leaves time to update every client. Without a grace period it stops at once. If the key has leaked, block it at once with `POST /admin/v1/keys/{id}:block`, then rotate it.

### Rotating the master key

The master key is `auth.master_key` in the configuration, usually read from a secret manager or an environment variable.

1. Set a new value.
2. Restart the instances one at a time.
3. Update the tools that use it.

Day-to-day administration should use personal sign-ins and keys rather than the master key.

### Rotating the key that seals stored secrets

Secrets saved in the database are sealed with the keys in `secrets.keys`. Credentials and SSO client secrets are examples.

1. Add a new key to `secrets.keys` on every instance, make it `secrets.active`, and restart them.
2. Run `llmvega rotate-secrets` once. It moves every stored secret to the new key.
3. Remove the old key from the configuration.

Never lose a key that still seals something. Back the keys up apart from the database, as [BACKUPS.md](../BACKUPS.md) describes.

### The key pepper

Virtual keys are stored as an HMAC made with `auth.key_pepper`. Changing the pepper makes every existing virtual key stop working. Treat it as permanent, and back it up with the secrets keys.

### Applying migrations

Run `llmvega migrate -c llmvega.yaml` once per upgrade, or leave `database.auto_migrate` on. See [scaling.md](scaling.md#rolling-out-a-new-version).

### Trimming the audit log

The gateway never removes audit entries itself. Run `LV_AUDIT_ADMIN_URL=postgres://… llmvega purge-audit --older-than-days 365` with a role that row-level security does not apply to. At least 30 days are always kept.

### Erasing someone's data

Run `POST /admin/v1/requests:erase`, or use "Erase their requests" on a customer's or a person's page. See [DATA_HANDLING.md](../DATA_HANDLING.md#erasing-one-persons-or-organizations-data).

### Backups and restores

See [BACKUPS.md](../BACKUPS.md).
