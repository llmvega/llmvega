# LLMVega Helm chart

Runs the LLMVega gateway and its dashboard on Kubernetes 1.27 or newer. PostgreSQL (17, with
pgvector for vector stores) and Valkey or Redis are yours to provide: a managed service, or an
operator in the cluster.

```sh
kubectl create namespace llmvega
kubectl -n llmvega create secret generic llmvega --from-env-file=prod.env
helm install llmvega deploy/helm/llmvega -n llmvega -f my-values.yaml
helm test llmvega -n llmvega
```

`prod.env` holds the gateway's keys and connection URLs, as for the compose stack
([`deploy/compose/prod.env.example`](../../compose/prod.env.example)): `LV_MASTER_KEY`,
`LV_KEY_PEPPER`, `LV_SECRETS_KEY` (all three from `llmvega setup init`), `LV_DATABASE_URL`,
`LV_METRICS_TOKEN` and providers' keys. A minimal `my-values.yaml`:

```yaml
image: {repository: ghcr.io/llmvega/llmvega, digest: "sha256:…"}
dashboard:
  image: {repository: ghcr.io/llmvega/llmvega-dashboard, digest: "sha256:…"}
secret: {existingSecret: llmvega}
env: [{name: LV_PUBLIC_URL, value: "https://llmvega.example.com"}]
config:
  redis: {url: "redis://valkey.cache:6379"}
  model_groups:
    - name: gpt-4o-mini
      deployments: [{provider: openai, model: gpt-4o-mini, api_key: "${env:OPENAI_API_KEY}"}]
ingress:
  enabled: true
  className: nginx
  gatewayHost: api.llmvega.example.com
  dashboardHost: llmvega.example.com
  tls: [{secretName: llmvega-tls, hosts: [api.llmvega.example.com, llmvega.example.com]}]
```

Then invite the first owner, and remove `auth.master_key` from `config`:

```sh
kubectl -n llmvega exec deploy/llmvega -- llmvega setup owner --email you@example.com
```

## What it makes

| Object | |
|---|---|
| Deployment and Service `llmvega` | The gateway. Every replica runs the same process: background work is shared out through the database, so there is no separate worker to run. Rolls without dropping requests: a new pod is ready before an old one stops, and a stopping pod finishes its streams first. |
| Job `llmvega-migrate` | A hook before install and upgrade: applies the release's migrations while the running pods keep serving ([COMPATIBILITY.md](../../../COMPATIBILITY.md)). Removed once it succeeds; a failed one is kept for its logs. |
| ConfigMap `llmvega` | `config`, as `/etc/llmvega/llmvega.yaml`. A change rolls the pods. |
| Deployment and Service `llmvega-dashboard` | The dashboard (`dashboard.enabled`). |
| HorizontalPodAutoscaler | `autoscaling.enabled`, on CPU. |
| PodDisruptionBudgets | One pod of each kept through node drains. |
| Ingress | `ingress.enabled`: the API and the dashboard each on its own host. |
| ServiceMonitor | `serviceMonitor.enabled`, for the Prometheus Operator, sending the metrics token from the Secret. |
| NetworkPolicies | `networkPolicy.enabled`: the gateway reachable only from the dashboard, the ingress controller and Prometheus. |

Pods meet the `restricted` Pod Security Standard: non-root, a read-only root file system, no
capabilities, the runtime's seccomp profile, and no service account token.

## Tested

Before each release, `scripts/helm-test.sh` installs the chart on a throwaway kind cluster in a
namespace held to the `restricted` standard, with PostgreSQL, Valkey and the mock provider beside
it, and checks that the migrations Job runs, `helm test` passes, calls are answered, the first owner
can be invited, and that an upgrade rolls the gateway with no call going unanswered.
