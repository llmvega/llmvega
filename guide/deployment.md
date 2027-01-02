# Deploying

Running LLMVega for others: what every deployment needs, the ready-made ways to run it, and what
to set for the database, health checks and shutting down. `scripts/guide-test.sh` runs the
commands on this page that need no cloud account.

## What every deployment needs

- **The gateway.** One binary, `llmvega`, or the image built from the repository's `Dockerfile`.
  Every instance runs the same process; there is no separate worker.
- **PostgreSQL 17,** with pgvector if you use vector stores. The gateway should connect as an
  ordinary role: row-level security keeps each organization's data apart, and a superuser or a role
  with `BYPASSRLS` skips it. The gateway warns at start if it does.
- **Redis or Valkey,** to run more than one instance. Without it, run one.
- **Three secrets,** from `llmvega setup init`: the master key, the pepper and the secrets key.
  Keep them out of the configuration file, in the environment or a secret manager, and back them up
  apart from the database. Without the pepper and the secrets key, a restored database's keys and
  stored credentials cannot be used ([BACKUPS.md](../BACKUPS.md)).
- **HTTPS** in front of the gateway and the dashboard, or `server.tls` on the gateway itself, and
  `server.public_url` set to where people open the dashboard, for the links in emails.

## Ways to run it

| Where | Use | What it makes |
|---|---|---|
| One machine | [`deploy/compose`](../deploy/compose/docker-compose.prod.yml) | The gateway, the dashboard, PostgreSQL, Valkey, Prometheus and Grafana, in Docker Compose |
| Kubernetes | [The Helm chart](../deploy/helm/llmvega/README.md) | The gateway and dashboard, a migrations job, autoscaling, an ingress, network policies; PostgreSQL and Redis are yours |
| AWS or Google Cloud | [The Terraform modules](../deploy/terraform/README.md) | ECS Fargate with RDS and ElastiCache, or Cloud Run with Cloud SQL and Memorystore |

On one machine:

```sh
cd deploy/compose
cp prod.env.example prod.env   # then fill it in
docker compose -f docker-compose.prod.yml --env-file prod.env up -d
docker compose -f docker-compose.prod.yml --env-file prod.env exec gateway llmvega setup owner --email you@example.com
```

The last command prints a link for the first owner to choose a password. On Kubernetes:

```sh
kubectl create namespace llmvega
kubectl -n llmvega create secret generic llmvega --from-env-file=prod.env
helm install llmvega deploy/helm/llmvega -n llmvega -f my-values.yaml
helm test llmvega -n llmvega
```

The chart's README has a `my-values.yaml` to start from. Elsewhere, run `llmvega serve` with
`LV_CONFIG` naming the configuration (a file, or an `s3://` or `gs://` address), and
`llmvega health` as the container's health check, since the image has no shell.

## The image with no file of your own

The gateway image has a built-in configuration at `/etc/llmvega/llmvega.yaml`
([`deploy/container/llmvega.yaml`](../deploy/container/llmvega.yaml)) that takes everything from
the environment. You add models and provider keys from the dashboard, so the image needs only
PostgreSQL and these variables:

| Variable | What it is |
|---|---|
| `LV_DATABASE_URL` | PostgreSQL, such as `postgres://llmvega:password@postgres:5432/llmvega` |
| `LV_MASTER_KEY` | The key with every permission: `sk-` and 32 or more random characters |
| `LV_KEY_PEPPER` | 64 random hex characters (`openssl rand -hex 32`). Never change it |
| `LV_SECRETS_KEY` | 64 random hex characters. It encrypts provider keys added in the dashboard |
| `LV_OWNER_EMAIL` | Optional. It makes the first owner at start, so you can sign in to the dashboard |
| `LV_OWNER_PASSWORD` | Needed with `LV_OWNER_EMAIL`: 12 or more characters |
| `LV_SECURE_COOKIE` | Optional. Set it to `false` when people open the dashboard over plain `http://` from another machine, such as a home server at `http://192.168.1.10:3000`: browsers drop secure cookies there, so sign-in would fail. Keep it on behind HTTPS |

```sh
docker network create llmvega
docker run -d --name postgres --network llmvega -e POSTGRES_USER=llmvega \
  -e POSTGRES_PASSWORD=change-me -e POSTGRES_DB=llmvega postgres:17
docker run -d --name gateway --network llmvega -p 4000:4000 \
  -e LV_DATABASE_URL=postgres://llmvega:change-me@postgres:5432/llmvega \
  -e LV_MASTER_KEY=sk-$(openssl rand -hex 24) \
  -e LV_KEY_PEPPER=$(openssl rand -hex 32) -e LV_SECRETS_KEY=$(openssl rand -hex 32) \
  -e LV_OWNER_EMAIL=you@example.com -e LV_OWNER_PASSWORD='a long passphrase' \
  ghcr.io/llmvega/llmvega:latest
docker run -d --name dashboard --network llmvega -p 3000:3000 \
  -e LLMVEGA_API_URL=http://gateway:4000 ghcr.io/llmvega/llmvega-dashboard:latest
```

Write down the three keys: a restarted gateway needs the same ones. Then open
`http://localhost:3000` and sign in as `LV_OWNER_EMAIL`.

The owner is made only when the instance has none, so a restart leaves it alone, and you can
remove the two owner variables after the first start. Change the password from the dashboard. To
use a file of your own, mount it at `/etc/llmvega/llmvega.yaml`; `auth.first_owner` works there too
([configuration reference](reference/configuration.md)).

## The database

New releases bring migrations. Apply them before starting the new release, while the instances of
the old one keep serving:

```sh
llmvega migrate
```

Instances that start together take turns, so the migrations run once. The Helm chart runs this as a
job before each install and upgrade; elsewhere, set `database.auto_migrate: false` and run it in your
pipeline. [COMPATIBILITY.md](../COMPATIBILITY.md) says what an upgrade may change and how to go back.

Each instance opens up to `database.max_connections` connections. That times the number of
instances, plus the migrations, must stay below PostgreSQL's own limit. The pool's other settings,
a read replica and IAM sign-in for Amazon RDS:

```yaml
database:
  url: "postgres://llmvega@db.example.internal:5432/llmvega?sslmode=require"
  max_connections: 20
  min_connections: 2           # kept open when idle
  acquire_timeout_secs: 10     # how long a request waits for a free connection
  max_lifetime_secs: 1800      # so connections move to a failed-over server in time
  read_url: "postgres://llmvega@db-replica.example.internal:5432/llmvega?sslmode=require"
  aws_iam:
    region: us-east-1
```

- `read_url` sends usage reports, request log searches and the dashboard's charts to a replica, so
  they do not load the primary. They lag behind it by the replica's delay.
- `aws_iam` signs in to RDS or Aurora with an IAM token in place of a password, made anew every ten
  minutes. The URL names the database user, which must be granted `rds_iam`. Credentials are found as
  for a Bedrock deployment: given ones, the `AWS_*` variables, a profile, a role to assume, or the
  role the gateway runs with. `llmvega migrate` signs in the same way.

## Health checks

| Address | Answers |
|---|---|
| `/healthz` | `200` while the process runs: for a liveness check |
| `/readyz` | `200` while the instance should be sent requests; `503` while it drains, or when it cannot reach Redis for routing state |
| `/readyz?verbose` | The same, with the version, the instance's name and whether each service answered |

The database is not part of `/readyz`: every instance shares it, so failing on it would take them
all out of service at once, while keys already checked keep working. `GET /admin/v1/status` says
what went wrong with each service, for those allowed to see it, and the dashboard's Health page shows
it.

## Shutting down and draining

On `SIGTERM` an instance answers `503` on `/readyz`, finishes the requests and streams it has, for
up to `server.shutdown_grace_secs` (30 by default), writes out the usage it recorded, and exits.
Give your platform's grace period a few seconds more than that.

To take one instance out of service without stopping it, drain it, from anywhere:

```sh
llmvega instances
llmvega instances drain <instance id>
llmvega instances resume <instance id>
```

A drained instance answers `503` on `/readyz`, so the load balancer sends it nothing new, but still
answers what reaches it. It stays drained until resumed. The same buttons are on the dashboard's
Health page, for those who may change deployments.

## More instances

Instances are alike and keep nothing of their own, so add them behind a load balancer with Redis
configured. Rate limits, budgets, which deployments are cooling down and the response cache are
shared through Redis; background work is shared out through the database, so each job runs once.
[operations/scaling.md](../operations/scaling.md) covers sizing and what happens when Redis is down,
and [operations/monitoring.md](../operations/monitoring.md) the metrics and alerts to watch.
