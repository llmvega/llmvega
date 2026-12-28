# Getting started

From nothing to a gateway that answers OpenAI's SDK, with a key for an application and a fallback
from one provider to another. You need PostgreSQL 15 or newer, an OpenAI key, and, for the
fallback, an Anthropic key.

`scripts/guide-test.sh` runs every step of this page against a mock provider, so the commands
below are the ones that work.

To try LLMVega in Docker instead, [examples/quickstart](../examples/quickstart) starts it with
PostgreSQL in one command.

## 1. Build it

LLMVega has no released binaries yet, so build it from a checkout of the repository, with Rust
1.85 or newer:

```sh
cargo build --release -p lv-gateway
export PATH="$PWD/target/release:$PATH"
```

## 2. A database

Make a database and a role that owns it:

```sh
psql -c "CREATE ROLE llmvega LOGIN PASSWORD 'choose-a-password'"
psql -c "CREATE DATABASE llmvega OWNER llmvega"
```

For vector stores, install pgvector and run `CREATE EXTENSION vector` in that database as a
superuser; LLMVega runs without it otherwise.

## 3. Secrets and a configuration

In a directory of its own:

```sh
llmvega setup init
```

This writes `llmvega.env`, readable only by you, with the gateway's three secrets: the master
key, the pepper keys are hashed with, and the key stored secrets are encrypted with. Keep it
private and backed up; without it, keys and stored secrets cannot be read. It also writes a
starter `llmvega.yaml`. Add your database and OpenAI key to `llmvega.env`:

```sh
LV_DATABASE_URL=postgres://llmvega:choose-a-password@localhost:5432/llmvega
OPENAI_API_KEY=sk-...
```

Then load it, check the configuration, and make the tables:

```sh
set -a; . ./llmvega.env; set +a
llmvega check
llmvega migrate
```

## 4. Start it

```sh
llmvega serve
```

It listens on port 4000. In another terminal, with `llmvega.env` loaded the same way:

```sh
curl localhost:4000/v1/chat/completions \
  -H "authorization: Bearer $LV_MASTER_KEY" -H 'content-type: application/json' \
  -d '{"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "Say hello"}]}'
```

`model` is the name of a *model group* in `llmvega.yaml`, not the provider's model name: the
starter configuration has one group, `gpt-4o-mini`, with one deployment on OpenAI. The response
headers say what the gateway did: `x-llmvega-model-group`, `x-llmvega-deployment-id`,
`x-llmvega-attempts`, and `x-llmvega-call-id` to find the request in the logs.

## 5. A key for your application

The master key can do anything; applications get keys of their own, limited to the models they
need. The `llmvega` command line calls the management API:

```sh
export LLMVEGA_URL=http://localhost:4000 LLMVEGA_API_KEY="$LV_MASTER_KEY"
llmvega keys create --name my-app --models gpt-4o-mini
```

The answer holds the key's secret, shown only this once. With it, OpenAI's SDK works unchanged:

```python
from openai import OpenAI

client = OpenAI(base_url="http://localhost:4000/v1", api_key="sk-...")  # the key just made
reply = client.chat.completions.create(
    model="gpt-4o-mini", messages=[{"role": "user", "content": "Say hello"}]
)
print(reply.choices[0].message.content)
```

The same key works with Anthropic's and Google's SDKs, at `http://localhost:4000` and
`http://localhost:4000/v1beta` ([examples](../examples/README.md)).

## 6. A second provider, and a fallback

Add a Claude group and send requests for `gpt-4o-mini` to it when OpenAI fails. Put
`ANTHROPIC_API_KEY=` in `llmvega.env`, and change `llmvega.yaml` to this:

```yaml
# llmvega.yaml
server: {host: 0.0.0.0, port: 4000}
auth:
  master_key: "${env:LV_MASTER_KEY}"
  key_pepper: "${env:LV_KEY_PEPPER}"
secrets:
  active: k1
  keys: {k1: "${env:LV_SECRETS_KEY}"}
database:
  url: "${env:LV_DATABASE_URL}"
model_groups:
  - name: gpt-4o-mini
    deployments:
      - {provider: openai, model: gpt-4o-mini, api_key: "${env:OPENAI_API_KEY}"}
  - name: claude
    deployments:
      - {provider: anthropic, model: claude-haiku-4-5, api_key: "${env:ANTHROPIC_API_KEY}"}
routing:
  num_retries: 2
  fallbacks:
    gpt-4o-mini: [claude]
```

Restart the gateway. When OpenAI fails, a request for `gpt-4o-mini` is retried twice and then
answered by Claude, with `x-llmvega-fallbacks` saying so. Which errors are retried and which fall
back is in the [error reference](reference/errors.md).

A key falls back only to models it may use, so give the key made above `claude` as well, with the
`id` from its answer:

```sh
llmvega keys update <id> --models gpt-4o-mini,claude
```

## 7. An owner for the dashboard

The master key is for getting started. Make the instance's owner, who signs in to the dashboard
with a password:

```sh
llmvega setup owner --email you@example.com
```

It prints a link to choose the password. Set `server.public_url` to the dashboard's address to
have the whole link printed. Once the owner can sign in, remove `master_key` from
`llmvega.yaml`, and use `llmvega login` instead of the master key for the command line.

## Next

- [Concepts](concepts.md): what model groups, routing, keys, teams, budgets and the rest are.
- [Deploying](deployment.md): running it for others.
- [Moving from another gateway](migrating.md): bringing a configuration and keys across.
- [Providers](providers.md): every provider and how each signs in.
- [Configuration reference](reference/configuration.md): every setting.
- [Operations](../operations/README.md): what to monitor, and the runbooks.
- Production: the Compose stack in `deploy/compose`, the Helm chart in `deploy/helm/llmvega`, or the
  Terraform modules in `deploy/terraform`.
