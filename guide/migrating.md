# Moving from another gateway

Moving to LLMVega from a gateway configured with the common `model_list` format: the
configuration converts with one command, applications keep their SDKs, and a small plugin keeps
the old keys working until every application has a new one. `scripts/guide-test.sh` runs the
commands on this page.

What does not move by itself is what the old gateway kept in its database: keys, teams, users,
budgets and spend. They are made again here, as described below, and the old gateway's history
stays with it.

## 1. The configuration

Set LLMVega up as in [Getting started](getting-started.md), steps 1 to 3, then convert the old
configuration:

```sh
llmvega import old-config.yaml -o models.yaml
```

It prints what it could not convert and what to do instead, or `everything was converted`:

- Each `model_list` entry becomes a deployment of the model group its `model_name` names, with the
  provider taken from the front of its `model` (`openai/gpt-4o`). Its key, address, API version,
  region, `rpm`, `tpm`, `order`, `weight`, `tags`, headers, timeouts and cloud credentials are kept,
  and so are `base_model`, `max_input_tokens`, `mode` and `access_groups` from `model_info`.
- `router_settings` becomes `routing`: the strategy, retries, timeouts, cooldowns, the three kinds
  of fallbacks, and tag filtering, with Redis's address in `redis`.
- `general_settings` gives its `master_key` and `database_url`. Its other settings, logging
  callbacks and caching are listed for you to set by hand: logging integrations are `exports`
  here, and the cache is the `cache` section.
- Values written `os.environ/NAME` become `${env:NAME}`. `environment_variables` are not copied,
  since they may be secrets; their names are listed, to be set in the environment instead.

Copy `model_groups` and `routing` from `models.yaml` into the `llmvega.yaml` that `llmvega setup
init` wrote, which already has the secrets, the database and the server, and check it:

```sh
llmvega check
```

## 2. Keys

Keys cannot be carried over: LLMVega keeps only a peppered hash of each key, and takes a key's
secret from elsewhere only in its own format. Make a key for each application, with the models it
needs, as in [Getting started](getting-started.md#5-a-key-for-your-application), or a team's own key
with `--service-account` ([Concepts](concepts.md#who-is-asking)).

So that applications can move to their new keys one at a time, the old keys can keep working
meanwhile, each acting as the new key that replaces it, with that key's models, budgets and limits.
[`examples/key_bridge.py`](../examples/key_bridge.py) is an `auth` plugin that does this. Make a map
from the SHA-256 digest of each old key to the id of its new key, so the map holds no usable
secret:

```sh
python3 -c 'import hashlib, sys; print(hashlib.sha256(sys.argv[1].encode()).hexdigest())' <old key>
```

```json
{"<digest of the old key>": "<id of the new key>"}
```

Give it a secret it shares with the gateway, in `llmvega.env`, and run it beside the gateway
with the map:

```sh
echo "KEY_BRIDGE_SECRET=$(openssl rand -hex 32)" >>llmvega.env
set -a; . ./llmvega.env; set +a
KEY_MAP=key-map.json python3 examples/key_bridge.py
```

Then add it to `llmvega.yaml`:

```yaml
plugins:
  - name: old-keys
    url: http://127.0.0.1:8703/
    hooks: [auth]
    signing_secret: "${env:KEY_BRIDGE_SECRET}"
```

The gateway asks the plugin about any key that is not one of its own, and keeps each answer for a
minute. Requests made with an old key are recorded as the new key's. Once no request has come in
with an old key for a while, remove the plugin, and the old keys stop working.

## 3. Teams, users, budgets and limits

Make them again with the `llmvega` command line, the dashboard, or the management API
(`/admin/v1`, described by `GET /admin/v1/openapi.json`). Every command takes `--data @file.json`
for the whole body, so a script can make them from an export of the old gateway's database:

```sh
llmvega teams create --data @team.json
```

[Concepts](concepts.md) explains teams, projects, organizations, budgets and rate limits as they
are here. People sign in to the dashboard with a password or through single sign-on (`auth.oidc`), which
can create them on their first sign-in (`identity.auto_provision`) and give them teams and roles
from their groups (`identity.team_mappings`, `identity.role_mappings`).

## 4. Applications

Applications change only the address they call and the key they send. OpenAI's, Anthropic's and
Google's SDKs work unchanged ([examples](../examples/README.md)), and so do the request fields
these gateways share: `metadata.tags`, `user` for the end user, and `fallbacks` and `guardrails`
for one request.

What differs:

- Response headers are `x-llmvega-*` ([Concepts](concepts.md#routing)), and errors have the codes
  in the [error reference](reference/errors.md).
- The management API is LLMVega's own, so scripts that managed the old gateway are rewritten
  against `/admin/v1` or the command line.

## 5. Switching over

Run LLMVega beside the old gateway, move applications across one at a time, and watch their requests, cost
and errors in the dashboard as they move. The old gateway can be turned off once the
last application has moved and the key bridge has gone quiet.
