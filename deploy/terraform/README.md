# Terraform modules

Two modules that run LLMVega on a cloud's managed services, each with its database, cache, keys
and configuration. On Kubernetes (EKS, GKE, AKS or your own), use the Helm chart in
[`deploy/helm/llmvega`](../helm/llmvega) instead.

| Module | Runs on | Database | Cache | Keys | Configuration |
|---|---|---|---|---|---|
| [`aws`](aws) | ECS Fargate behind an Application Load Balancer | RDS for PostgreSQL 17 | ElastiCache for Valkey, over TLS | Secrets Manager | S3 |
| [`gcp`](gcp) | Cloud Run | Cloud SQL for PostgreSQL 17, private address only | Memorystore for Redis, with AUTH | Secret Manager | Cloud Storage |

Both:

- generate the master key, pepper and secrets key once, store them in the cloud's secret manager,
  and give them to the gateway as environment variables, never in the configuration file;
- write the configuration (`config`, with the database, cache and server settings laid over it) to
  a private bucket that only the gateway may read, and start the gateway with `LV_CONFIG` pointing
  there, so a changed configuration rolls out new instances;
- upgrade by rolling: new instances apply their release's migrations as they start while the old
  ones keep serving ([COMPATIBILITY.md](../../COMPATIBILITY.md));
- keep the database private, encrypted, backed up daily and protected from deletion
  (`deletion_protection`, on by default).

The generated keys are also in Terraform's state. Keep the state in an encrypted, access-controlled
backend, and back the keys up apart from the database ([BACKUPS.md](../../BACKUPS.md)): without the
pepper and secrets key, a restored database's keys and stored secrets cannot be used.

## AWS

```hcl
module "llmvega" {
  source = "github.com/llmvega/llmvega-gateway//deploy/terraform/aws?ref=v0.1.0"

  vpc_id             = module.vpc.vpc_id
  private_subnet_ids = module.vpc.private_subnets # with a NAT gateway: providers are on the internet
  public_subnet_ids  = module.vpc.public_subnets
  certificate_arn    = aws_acm_certificate.llmvega.arn
  gateway_host       = "api.llmvega.example.com"
  dashboard_host     = "llmvega.example.com"
  gateway_image      = "ghcr.io/llmvega/llmvega@sha256:…"
  dashboard_image    = "ghcr.io/llmvega/llmvega-dashboard@sha256:…"

  config = {
    model_groups = [{
      name        = "gpt-4o-mini"
      deployments = [{ provider = "openai", model = "gpt-4o-mini", api_key = "$${env:OPENAI_API_KEY}" }]
    }]
  }
  extra_secrets = { OPENAI_API_KEY = aws_secretsmanager_secret.openai.arn }
}
```

Point both host names at `load_balancer_dns_name`. Bedrock deployments use the task's role: give it
access with `task_role_policy_arns`.

## Google Cloud

```hcl
module "llmvega" {
  source = "github.com/llmvega/llmvega-gateway//deploy/terraform/gcp?ref=v0.1.0"

  project_id      = "my-project"
  region          = "europe-west2"
  network         = google_compute_network.main.id
  subnetwork      = google_compute_subnetwork.main.id
  gateway_image   = "europe-west2-docker.pkg.dev/my-project/llmvega/llmvega@sha256:…"
  dashboard_image = "europe-west2-docker.pkg.dev/my-project/llmvega/llmvega-dashboard@sha256:…"
  gateway_roles   = ["roles/aiplatform.user"] # Vertex AI, as the gateway's service account

  config = {
    model_groups = [{
      name        = "gemini"
      deployments = [{ provider = "vertex_ai", model = "gemini-2.5-flash", region = "europe-west2" }]
    }]
  }
}
```

The project needs the Cloud Run, Cloud SQL Admin, Memorystore for Redis, Secret Manager, Service
Networking and Compute APIs turned on. Cloud Run allows anyone to reach the services (the gateway
checks keys itself): an organization policy that forbids `allUsers` needs an exception, or a load
balancer with Identity-Aware Proxy in front. Cloud Run keeps `/healthz` for itself, so from outside
it answers with Google's own 404: point uptime checks at `/readyz`. (The module's own probes reach
the container directly and use both.)

To tear a test deployment down, set `deletion_protection = false` and apply before destroying. Even
then Google keeps the private network link for a while after the database and Cloud Run are gone,
from hours to a few days, so the last `terraform destroy` of the network may fail with "Producer
services … are still using this connection" and must be run again later. These leftovers cost
nothing.

## After applying

1. Invite the first owner. `llmvega setup owner` runs where the gateway runs, with its
   configuration and keys:
   - **AWS:** run the `setup_owner_command` output (with the owner's address in place of
     `you@example.com`); the link to choose a password is printed to the task's log, in `log_group`.
   - **Google Cloud:** set `owner_email`, apply, run the `setup_owner_command` output, and read the
     link in the job's log. Then remove `owner_email` and apply again.
2. Set `bootstrap_master_key = false` and apply again: the gateway then runs on people's sign-ins
   and the keys they make.
3. Both modules connect the gateway as the database user they create, which owns the tables; row-
   level security is forced on them, so it binds that user too unless the platform lets it bypass
   row-level security, which the gateway warns about at start. Back up with a separate role
   ([BACKUPS.md](../../BACKUPS.md)), or use the platform's snapshots.

## What is and is not tested

`terraform validate`, and `terraform test` with mocked providers (`tests/`), check every module
before each release: that no secret reaches the configuration file, that the data stays private and
encrypted, that only the load balancer reaches the tasks and only the tasks the data, and the
variants without a dashboard or a master key. They do not create anything in a cloud: an apply
against real accounts is part of the release's live verification. Known limits:

- **Google Cloud:** the cache is reached without TLS (on the private network, with AUTH), because
  Memorystore's certificates come from a private authority the gateway's Redis client does not
  trust. The dashboard calls the gateway through its public address, so the gateway sees the
  dashboard's address rather than the browser's for sign-in rate limits.
- **Both:** each instance's usage write-ahead log is on its own disk, which goes with the instance;
  events still waiting there when an instance is replaced are lost (normally none: they are written
  within a second).
