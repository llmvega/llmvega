# Scaling

## What instances share

Instances keep nothing of their own that others need, so any of them can take any request. They share two services:

- **PostgreSQL** holds everything that is kept: settings and models added from the dashboard, keys, people and teams, request logs, spend, budgets' records and the audit log.
- **Redis** (or Valkey) holds what instances must agree on from one request to the next: rate-limit and budget counters, which deployments are cooling down, usage events on their way to the database, the records waiting for log destinations, and the response cache when it is kept in Redis.

Without Redis, run a single instance. `redis.namespace` lets several LLMVega deployments share one Redis without seeing each other's keys.

Work done once a day, such as writing the FOCUS cost file, is done by whichever instance gets to it first. A run that never finished is taken over by another instance after a while.

## Sizing

The gateway mostly waits on providers, so an instance holds many calls open at once. Size from your own traffic: watch CPU and memory per instance, `llmvega_deployment_in_flight`, and the queue wait in [monitoring.md](monitoring.md), and add instances when CPU stays high. The Helm chart runs 2 replicas by default, and scales between 2 and 10 on CPU with `autoscaling.enabled`.

Keep in mind:

- **Database connections.** Each instance opens up to `database.max_connections`. That times the number of instances, plus the migrations job, must stay below PostgreSQL's own `max_connections`. Put a connection pooler in front of PostgreSQL if it would not.
- **Parallel limits.** A limit on parallel calls hands out slots that last `rate_limits.parallel_lease_secs` (900 by default) if an instance crashes holding them. Keep it longer than your longest request.
- **Usage events.** Without Redis, events wait in `usage.wal_dir` when the database cannot take them. Put it on a disk that outlasts a restart.

## When Redis is down

`rate_limits.on_redis_down` decides what rate limits do:

| Value | What happens |
|---|---|
| `local` (the default) | Each instance enforces its share of each limit by itself. Set `rate_limits.expected_instances` to the number of instances, so that the shares add up to the limit. |
| `open` | Nothing is limited until Redis returns. |
| `closed` | Requests under a limit are refused until Redis returns. |

Budget checks and routing fall back to each instance's own counts, and a response cache in Redis misses. `/readyz` answers `503` meanwhile; see [the runbook](runbooks.md#redis-is-unreachable) for what that means for your load balancer.

## Rolling out a new version

[COMPATIBILITY.md](../COMPATIBILITY.md#upgrading) describes a rolling upgrade with no time out of service: back up, apply the new release's migrations while the current instances keep serving, then replace the instances one at a time. Migrations only add to the schema, so the old and new releases run side by side, and going back to the previous release needs no restore. The Helm chart applies migrations in a job before any pod is replaced (`migrations.enabled`).

## More than one region

Budgets and rate limits hold across every instance that shares the same PostgreSQL and Redis. Instances in another region can share them too, at the cost of the round trips to them on each request.

Separate deployments in each region, each with its own database and Redis, keep requests close to their data, but then each region has its own keys, budgets and limits, and nothing adds them up across regions.
