# Configuration reference

<!-- Written by `LV_UPDATE_REFERENCE=1 cargo test -p lv-config --test reference` from the code; do not edit. -->

Every setting `llmvega.yaml` accepts, with its type, its default and what it does. In any string,
`${env:NAME}` is replaced with an environment variable (`${env:NAME:-default}` when it may be unset),
and `${secret:MANAGER:NAME}` with a secret read from one of `secret_managers`. `llmvega check`
validates a file without starting the gateway or changing the database, and `llmvega config-schema` prints the JSON Schema
this page is written from, for editors that check YAML against one.

Fields marked *required* must be given whenever their section is. Unknown fields are refused.

## Top level

| Field | Type | Default | Description |
|---|---|---|---|
| `alerts` | [object](#alerts) |  | Email alerts about budgets, outages, failures, slow and hanging requests, and a daily report. |
| `audit` | [object](#audit) |  | The audit log of administrative changes. |
| `auth` | [object](#auth) |  | Who may call the gateway, and how people and programs sign in. |
| `auto_routers` | list of [object](#auto_routers) | `[]` | Model names that stand for a choice between model groups, made by what each request asks. |
| `budgets` | [object](#budgets) |  | What happens as budgets run low and run out. |
| `cache` | [object](#cache) |  | Response caching: exact matches only, off until enabled. |
| `database` | [object](#database) |  | PostgreSQL for virtual keys, tenants and the audit log. Without it, only the master key authenticates and the admin API is unavailable. |
| `email` | [object](#email) |  | Sends invitations, password resets and key-expiry warnings. Without it those are not sent. |
| `exports` | [object](#exports) |  | Sending request logs elsewhere: webhooks, OpenTelemetry and object storage. |
| `files` | [object](#files) |  | Files uploaded through `/v1/files` and the batches made from them (needs `database`). |
| `focus` | [object](#focus) |  | A daily cost file in the FinOps FOCUS format, written to a bucket. |
| `guardrails` | list of [object](#guardrails) | `[]` | Services that look at what is asked and answered, and allow, block or mask it. |
| `mcp_servers` | list of [object](#mcp_servers) |  | MCP servers whose tools the gateway offers at `/mcp`, to callers granted them. |
| `metrics` | [object](#metrics) |  | What Prometheus can read at `/metrics`. |
| `model_groups` | list of [object](#model_groups) |  | The model names callers ask for, each served by one or more deployments. |
| `model_hub` | [object](#model_hub) |  | The catalogue of models, with their capabilities and prices. |
| `pass_through` | [object](#pass_through) |  | Routes that forward a provider's own API, or any service, as it is sent. |
| `plugins` | list of [object](#plugins) |  | Services called at points requests pass through: custom auth, routing, before and after the model call, and logging. |
| `pricing` | [object](#pricing) |  | How the prices in the catalog become what requests are charged. |
| `prompts` | list of [object](#prompts) |  | Prompt templates requests name with `prompt_id`, besides those added while running. |
| `rate_limits` | [object](#rate_limits) |  | How rate limits behave. The limits themselves are managed through `/admin/v1/rate_limits`. |
| `redis` | [object](#redis) |  | Shared routing state for multi-instance deployments. Without it, state is per instance. |
| `responses` | [object](#responses) |  | The stateful Responses API. Off by default, because turning it on keeps conversation content. |
| `routing` | [object](#routing) |  | How a deployment is chosen within a group, and what happens when calls fail. |
| `search_tools` | list of [object](#search_tools) | `[]` | Web search services callers reach through `/v1/search`, besides those added while running. |
| `secret_managers` | list of [object](#secret_managers) |  | Where `${secret:MANAGER:NAME}` references are read from. |
| `secrets` | [object](#secrets) |  | The keys that protect secrets stored in the database. Without this section they are protected by a key derived from `auth.key_pepper`, which then cannot be replaced. |
| `server` | [object](#server) |  | Where and how the gateway listens. |
| `team_models` | [object](#team_models) |  | Models teams add with their own credentials. A team's administrator chooses where the gateway sends requests and what it presents, so what they may choose is limited here. |
| `tracing` | [object](#tracing) |  | Sending traces out over OTLP. |
| `usage` | [object](#usage) |  | How usage is recorded: request logs, how long they are kept, and what they hold. |
| `vector_stores` | [object](#vector_stores) |  | Vector stores (`/v1/vector_stores`, needs `database` with pgvector). |

## `alerts`

Alerts by email (needs `email`) and webhook. Each instance watches, and instances sharing a database send each alert once between them.

| Field | Type | Default | Description |
|---|---|---|---|
| `check_every_secs` | integer | `30` | How often health, failures and slow requests are looked at. |
| `daily_report_hour_utc` | integer | `8` | The hour, in UTC, at which yesterday's report is sent. |
| `down_for_secs` | integer | `60` | How long a deployment, or every deployment of a group, must stay out of rotation before an alert, so that a moment's trouble is not reported. |
| `failure_spike` | [object](#alertsfailure_spike) |  | When a rise in failures is reported. |
| `hanging_after_secs` | integer | `600` | A request with no answer after this long is reported. Streamed answers count from their first byte, so a long stream is not hanging. |
| `rules` | list of [object](#alertsrules) | `[]` | Who is told of what. More can be added through `/admin/v1/alert_rules`. |
| `slow_requests` | [object](#alertsslow_requests) |  | When slow requests are reported. |

### `alerts.failure_spike`

When a model group counts as failing.

| Field | Type | Default | Description |
|---|---|---|---|
| `error_rate` | number | `0.5` | The share of them that failed, from 0 to 1, at which to alert. |
| `min_requests` | integer | `20` | Fewer requests than this in the window say nothing. |
| `window_secs` | integer | `300` | Over how long requests are counted. |

### `alerts.rules[]`

Who is told of which alerts. The same shape is used in the file and through the management API.

| Field | Type | Default | Description |
|---|---|---|---|
| `emails` | list of string | `[]` | Who is mailed. |
| `enabled` | boolean | `true` | Off keeps it configured but sends nothing. |
| `kinds` | list of `budget_soft_limit`, `budget_exhausted`, `deployment_down`, `model_group_down`, `failure_spike`, `slow_requests`, `hanging_requests`, `service_down`, `export_failing`, `daily_report` | `[]` | What about. Empty means everything. |
| `name` | string | `""` | Letters, digits, `-` and `_`; unique. |
| `repeat_after_mins` | integer | `60` | The same alert, about the same thing, is sent again only after this long while it lasts. |
| `webhooks` | list of [object](#alertsruleswebhooks) | `[]` | Where alerts are posted, such as a Slack channel's incoming webhook. |

#### `alerts.rules[].webhooks[]`

An address alerts are posted to.

| Field | Type | Default | Description |
|---|---|---|---|
| `format` | `json`, `slack`, `teams`, `discord` | `"json"` | How the alert is written, for the service it goes to. `json`: `{kind, subject, body, resolved, sent_at}`. `slack`: A Slack incoming webhook's `{text}`, also taken by Mattermost and Rocket.Chat. `teams`: A Microsoft Teams workflow's or connector's `{text}`. `discord`: A Discord webhook's `{content}`. |
| `url` *required* | string |  | Often a secret in itself (a Slack or Teams webhook's address is enough to post): give it as `${secret:...}` or `${env:...}`. |

### `alerts.slow_requests`

When a model group counts as slow.

| Field | Type | Default | Description |
|---|---|---|---|
| `min_count` | integer | `5` | How many slow requests in the window to alert at. |
| `threshold_ms` | integer | `60000` | A request taking at least this long, from arrival to its last byte, is slow. |
| `window_secs` | integer | `300` | The window slow requests are counted in. |

## `audit`

| Field | Type | Default | Description |
|---|---|---|---|
| `redact_fields` | list of string | `[]` | Field names whose values never reach the audit log, besides the built-in ones (passwords, secrets, tokens, API keys, credentials, cookies). Matched as whole words, at any depth. |

## `auth`

| Field | Type | Default | Description |
|---|---|---|---|
| `allow_unauthenticated` | boolean | `false` | Run without any authentication. Only for local development; must be set explicitly. |
| `allowed_ips` | list of string | `[]` | Client addresses (CIDRs) allowed to call authenticated routes; empty allows all. |
| `cli_login` | [object](#authcli_login) |  | Keys minted by command-line sign-in. |
| `customers` | [object](#authcustomers) |  | End users named on requests. |
| `default_user` | [object](#authdefault_user) |  | What every new user starts with. |
| `disable_password_login` | boolean | `false` | Once a single sign-on provider is set up, nobody signs in to the dashboard with a password, and passwords can no longer be set, reset or used to accept an invitation. Ignored while no provider is set up, so this cannot lock everyone out; the master key still reaches the API. |
| `end_user_headers` | list of string | `[]` | Headers naming the end user of a request, besides `x-llmvega-end-user-id`. |
| `first_owner` | [object](#authfirst_owner) |  | Makes the first owner when the gateway starts with a database and no owner yet, so a new instance can be signed in to without `llmvega setup owner`. Ignored once an owner exists. |
| `introspection` | [object](#authintrospection) |  | Accept opaque tokens, checked with the provider's introspection endpoint (RFC 7662). |
| `jwt` | [object](#authjwt) |  | Accept signed JWTs from an identity provider as bearer tokens. |
| `key_cache_redis` | boolean | `false` | Also cache resolved keys in Redis (`redis`), so instances share lookups and a restart starts warm. |
| `key_cache_ttl_secs` | integer |  | Seconds an authenticated key stays cached before the database is consulted again. |
| `key_expiry_alert_days` | integer |  | Warn a key's owner by email this many days before it expires (needs `email`). |
| `key_headers` | list of string | `[]` | Headers that may carry a key, besides `Authorization` and the ones major SDKs use. |
| `key_pepper` | string |  | Server-side secret mixed into every key hash. Required with a database; changing it invalidates every virtual key. |
| `key_rotation` | [object](#authkey_rotation) |  | Rotates keys on their schedule. Without it, keys cannot be given a schedule. |
| `key_storage` | [object](#authkey_storage) |  | Writes the secret of every key created or rotated through the management API to a secret manager, as well as returning it. A key is created, or rotated, only once this has worked. |
| `master_key` | string |  | A key with every permission, for setting up and emergencies. Give applications virtual keys instead. |
| `oidc` | list of [object](#authoidc) |  | Single sign-on providers for the dashboard (OpenID Connect). More can be added at runtime, through `/admin/v1/sso_providers`. |
| `session` | [object](#authsession) |  | Dashboard sessions. |
| `trusted_header` | [object](#authtrusted_header) |  | Accept identity headers set by a trusted proxy such as oauth2-proxy. |

### `auth.cli_login`

| Field | Type | Default | Description |
|---|---|---|---|
| `key_lifetime_secs` | integer | `86400` | How long a key minted by `llmvega login` lasts. |

### `auth.customers`

| Field | Type | Default | Description |
|---|---|---|---|
| `auto_create` | boolean | `false` | Record end users on first sight, so they can be managed and limited later. Anyone with a key can then add rows by naming new end users. |
| `default_models` | list of string | `[]` | Limits for customers created this way. |
| `default_regions` | list of string | `[]` | Regions they may be served in. |

### `auth.default_user`

| Field | Type | Default | Description |
|---|---|---|---|
| `grants` | list of [object](#authdefault_usergrants) |  | `group` is ignored here: these hold for everyone. |
| `models` | list of string | `[]` | Models every new user may use. |
| `organizations` | list of string | `[]` | Organizations (ids) every new user joins. |
| `teams` | list of string | `[]` | Teams (ids) every new user joins. |

#### `auth.default_user.grants[]`

| Field | Type | Default | Description |
|---|---|---|---|
| `role` *required* | string |  | The role given. |
| `scope_id` | string |  | The organization's, team's or project's id; none for `instance`. |
| `scope_type` *required* | string |  | `instance`, `organization`, `team` or `project`. |

### `auth.first_owner`

The instance's first owner, made at start when there is none yet.

| Field | Type | Default | Description |
|---|---|---|---|
| `email` | string | `""` | Their email address, which they sign in with. Empty leaves `first_owner` off, so it can be given as `${env:LV_OWNER_EMAIL:-}`. |
| `password` | string | `""` | Their password, held to the same rules as any other: 12 or more characters, not a common one. Kept secret like a password; change it from the dashboard after signing in. |

### `auth.introspection`

| Field | Type | Default | Description |
|---|---|---|---|
| `client_id` *required* | string |  | What the gateway signs in to it as. |
| `client_secret` *required* | string |  | With `client_id`. |
| `default_scopes` | list of string | `["inference"]` | Key scopes when the token carries none. |
| `identity` | [object](#pluginsidentity) |  | How a user a token names is found, or created. |
| `scopes_claim` | string | `"scope"` | The field holding key scopes. |
| `subject_claim` | string | `"sub"` | The field naming the user. |
| `team_claim` | string |  | A field naming the team (its id) the token acts in. |
| `url` *required* | string |  | The provider's introspection endpoint. |

### `auth.jwt`

| Field | Type | Default | Description |
|---|---|---|---|
| `audience` *required* | string |  | The `aud` tokens must carry. |
| `auto_create_teams` | boolean | `false` | Creates a team named by `team_name_claim` if there is none yet. |
| `default_scopes` | list of string | `["inference"]` | Key scopes (`inference`, `admin`, ...) when the token carries none. |
| `identity` | [object](#pluginsidentity) |  | How a user a token names is found, or created. |
| `issuer` *required* | string |  | The `iss` tokens must carry, whose discovery document gives the signing keys. |
| `jwks_url` | string |  | Defaults to the `jwks_uri` in the issuer's discovery document. |
| `organization_claim` | string |  | A claim naming the organization (its id) the token acts in, when it names no team. The holder must already belong to it. |
| `scopes_claim` | string | `"scope"` | The claim holding key scopes. |
| `subject_claim` | string | `"sub"` | The claim naming the user. |
| `team_claim` | string |  | A claim naming the team (its id) the token acts in. Without one, no model can be called. |
| `team_name_claim` | string |  | A claim naming the team by name, looked up in `team_organization_id`. The token's holder becomes a member for as long as tokens say so. |
| `team_organization_id` | string |  | The organization `team_name_claim` teams are looked up, and created, in. |

### `auth.key_rotation`

Where new secrets of rotating keys go: a webhook, a secret manager, or both. A key rotates only once every one of them has accepted its new secret.

| Field | Type | Default | Description |
|---|---|---|---|
| `secret_manager` | [object](#authkey_storage) |  | Writes each new secret to a secret manager. |
| `signing_secret` | string |  | Signs what is sent to `webhook_url`, in `x-llmvega-signature`. |
| `webhook_url` | string |  | Receives each new secret, signed with `signing_secret`. |

### `auth.key_storage`

Where a key's secret is written in a secret manager.

| Field | Type | Default | Description |
|---|---|---|---|
| `manager` *required* | string |  | The `name` of an entry in `secret_managers`. |
| `name` *required* | string |  | The secret's name. `{key_id}` is replaced with the key's id, and must appear, so that each key has its own secret. |

### `auth.oidc[]`

| Field | Type | Default | Description |
|---|---|---|---|
| `client_id` *required* | string |  | This gateway's client id with the provider. |
| `client_secret` *required* | string |  | With `client_id`. |
| `id` *required* | string |  | Short name used in the sign-in URL. |
| `identity` | [object](#pluginsidentity) |  | How a user who signs in is found, or created. |
| `issuer` *required* | string |  | The provider's issuer URL, whose discovery document is read. |
| `redirect_uri` *required* | string |  | This gateway's `/auth/sso/<id>/callback`, as registered with the provider. |
| `scopes` | list of string | `["openid","email","profile"]` | The scopes asked for at sign-in. |

### `auth.session`

| Field | Type | Default | Description |
|---|---|---|---|
| `absolute_secs` | integer | `604800` | A session ends this long after sign-in, however active it is. |
| `idle_secs` | integer | `28800` | A session ends after this long without a request. |
| `secure_cookie` | boolean | `true` | Mark cookies `Secure`. Turn off only when the dashboard is opened over plain HTTP, such as a home server at `http://192.168.1.10:3000`: browsers drop `Secure` cookies there. Also `"true"` or `"false"`, so it can come from the environment. |

### `auth.trusted_header`

Believed only from `server.trusted_proxies`; anyone else's copy of these headers is ignored.

| Field | Type | Default | Description |
|---|---|---|---|
| `default_scopes` | list of string | `["inference"]` | The key scopes of the users it names. |
| `email_header` | string |  | The header with their email address. |
| `groups_header` | string |  | The header with their groups, for `identity` mappings. |
| `identity` | [object](#pluginsidentity) |  | How a user it names is found, or created. |
| `team_header` | string |  | The header naming their team (its id). |
| `user_header` *required* | string |  | The header naming the user. |

## `auto_routers[]`

A model name that stands for a choice between model groups, made by what each request asks.

| Field | Type | Default | Description |
|---|---|---|---|
| `default` *required* | string |  | Where a request goes when nothing else is chosen. |
| `embedding_model` | string |  | `semantic`: the model group that embeds prompts and examples. |
| `kind` *required* | `semantic`, `complexity` |  | `semantic` chooses by likeness to each route's examples; `complexity` by how demanding the prompt looks. `semantic`: By how much the prompt resembles each route's example phrases, embedded with `embedding_model`. `complexity`: By rules judging how hard the prompt is, to the model of its tier. |
| `name` *required* | string |  | The name callers ask for, and keys are granted. |
| `routes` | list of [object](#auto_routersroutes) | `[]` | `semantic`: the routes. |
| `threshold` | number | `0.5` | `semantic`: the least cosine similarity to a route's closest example for it to be chosen. |
| `tiers` | [object](#auto_routerstiers) |  | `complexity`: the model of each tier. |

### `auto_routers[].routes[]`

One route of a semantic auto-router.

| Field | Type | Default | Description |
|---|---|---|---|
| `model` *required* | string |  | The model group requests like these go to. |
| `utterances` *required* | list of string |  | Phrases typical of such requests. |

### `auto_routers[].tiers`

The model of each tier of a complexity auto-router; a tier without one goes to `default` (`reasoning` to `complex` first).

| Field | Type | Default | Description |
|---|---|---|---|
| `complex` | string |  | The model group for demanding prompts; unset uses `default`. |
| `medium` | string |  | The model group for middling prompts; unset uses `default`. |
| `reasoning` | string |  | The model group for prompts that need reasoning; unset uses `complex`, then `default`. |
| `simple` | string |  | The model group for simple prompts; unset uses `default`. |

## `budgets`

How budgets behave. The budgets themselves are managed through `/admin/v1/budgets`.

| Field | Type | Default | Description |
|---|---|---|---|
| `alert_emails` | list of string | `[]` | Told when a budget passes its soft limit or runs out (needs `email`). |
| `exceeded_status` | integer |  | The status of a refusal, 429 or 402. OpenAI clients already handle 429, which is the default. |
| `throttle_from` | string or number |  | From this fraction of a limit, requests are held back increasingly, up to `throttle_max_ms`. |
| `throttle_max_ms` | integer | `2000` | The longest a request is held back. |

## `cache`

| Field | Type | Default | Description |
|---|---|---|---|
| `azure` | [object](#cacheazure) |  | An Azure Blob Storage container. |
| `backend` | `memory`, `redis`, `disk`, `s3`, `azure` | `"memory"` | `memory`: In this instance's memory, up to `max_bytes`. `redis`: In Redis, shared by every instance. `disk`: In files under `disk_path`, up to `max_bytes`. `s3`: S3, or a store that speaks its API, such as Google Cloud Storage's interoperability API. `azure`: Azure Blob Storage. |
| `call_types` | list of string |  | Which of [`CACHEABLE_CALLS`] are cached. |
| `disk_path` | string |  | For the disk backend. |
| `enabled` | boolean | `false` | Turns the response cache on. |
| `encrypt` | boolean | `true` | Encrypts what leaves this process, with a key derived from `auth.key_pepper`. |
| `lookup_timeout_ms` | integer | `100` | How long to wait for the backend before treating a lookup as a miss. |
| `max_bytes` | integer | `268435456` | How much the memory and disk backends hold. |
| `max_entry_bytes` | integer | `4194304` | A larger response is not kept. |
| `max_ttl_secs` | integer | `86400` | The most a request or a policy may ask for. |
| `mode` | `default_on`, `default_off` | `"default_on"` | `default_on`: Everything is cached unless it says otherwise. `default_off`: Only what asks with `use-cache`. |
| `redis` | [object](#cacheredis) |  | For the redis backend: Sentinel, a cluster, or TLS with an authority of its own. |
| `redis_url` | string |  | For the redis backend, if not the `redis` section's server. Or `redis`, for more than one server. |
| `s3` | [object](#caches3) |  | An S3 bucket, or one in a store that speaks S3's API. |
| `shared_namespace` | boolean | `false` | Lets every tenant's identical requests share answers, which also lets one tenant tell what another has asked by how fast it is answered. A team's own models are never shared. |
| `ttl_secs` | integer | `3600` | How long an answer is kept, unless a request or a policy asks otherwise. |

### `cache.azure`

An Azure Blob Storage container.

| Field | Type | Default | Description |
|---|---|---|---|
| `access_key` | string |  | The storage account's access key (shared key). Or `sas_token`. |
| `account` | string | `""` | The storage account. |
| `container` | string | `""` | The container. |
| `endpoint` | string |  | For anything but `https://<account>.blob.core.windows.net`, such as another cloud or an emulator. |
| `prefix` | string | `""` | Where in the container entries go. |
| `sas_token` | string |  | A shared access signature for the container, without the leading `?`. |

### `cache.redis`

Where the redis cache backend is, when it is not the `redis` section's server.

| Field | Type | Default | Description |
|---|---|---|---|
| `ca_file` | string |  | A PEM certificate authority to trust for TLS instead of the system's (standalone and cluster). |
| `master_name` | string |  | Sentinel: the name the sentinels know the master by. |
| `mode` | `standalone`, `sentinel`, `cluster` | `"standalone"` | How the servers in `urls` are reached. `standalone`: A single server. `sentinel`: A master found through Sentinel, followed through failovers. `cluster`: A Redis Cluster. |
| `password` | string |  | Sentinel: the master's password. |
| `tls` | boolean | `false` | Sentinel: reach the master over TLS. |
| `urls` | list of string | `[]` | `redis://` or `rediss://` (TLS). Standalone: the server. Sentinel: the sentinels, whose own credentials go in their URLs. Cluster: any of its nodes, the first one's credentials used for all. |
| `username` | string |  | Sentinel: the master's credentials, which are not those of the sentinels. |

### `cache.s3`

An S3 bucket, or one in a store that speaks S3's API.

| Field | Type | Default | Description |
|---|---|---|---|
| `access_key_id` | string |  | Left out, the `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` variables. |
| `bucket` | string | `""` | The bucket. |
| `endpoint` | string |  | For a store other than AWS's, such as `https://storage.googleapis.com`. |
| `path_style` | boolean | `false` | Addresses the bucket in the path rather than the host name, as most such stores want. |
| `prefix` | string | `""` | Where in the bucket entries go. |
| `region` | string | `""` | The bucket's region. |
| `secret_access_key` | string |  | With `access_key_id`. |
| `session_token` | string |  | With `access_key_id`, for temporary credentials. |

## `database`

| Field | Type | Default | Description |
|---|---|---|---|
| `acquire_timeout_secs` | integer | `10` | How long a request waits for a free connection before it fails. |
| `auto_migrate` | boolean | `true` | Apply pending migrations at startup (use `llmvega migrate` in production pipelines). |
| `aws_iam` | [object](#databaseaws_iam) |  | Signs in to Amazon RDS or Aurora with an IAM authentication token in place of the URL's password, made anew before each one expires. The URL names the user and should ask for TLS (`?sslmode=require`). |
| `idle_timeout_secs` | integer | `600` | An idle connection is closed after this long. 0 keeps them. |
| `max_connections` | integer | `20` | The most connections this instance opens. |
| `max_lifetime_secs` | integer | `1800` | A connection is replaced after this long, so connections move to a failed-over or resized server in time. 0 keeps them. |
| `min_connections` | integer | `0` | Connections kept open even when idle. |
| `read_url` | string |  | A read replica, for usage reports, request log searches and the dashboard's charts, so they do not load the primary. What they show lags behind by the replica's delay. Takes the same pool settings, and `aws_iam` when set. |
| `url` *required* | string |  | A PostgreSQL connection URL, such as `postgres://llmvega:PASSWORD@db:5432/llmvega`. |

### `database.aws_iam`

Signing in to Amazon RDS with IAM.

| Field | Type | Default | Description |
|---|---|---|---|
| `credentials` | map of string | `{}` | Credentials, as a Bedrock deployment takes them. Left out, those where the gateway runs. |
| `region` *required* | string |  | The database's region. |

## `email`

| Field | Type | Default | Description |
|---|---|---|---|
| `from` *required* | string |  | The sender, such as `LLMVega <llmvega@example.com>`. |
| `host` *required* | string |  | The SMTP server. |
| `password` | string |  | For signing in to it, with `username`. |
| `port` | integer | `587` | Its port, such as 587 for `starttls` or 465 for `tls`. |
| `tls` | `starttls`, `tls`, `none` |  | How the connection is protected. `starttls`: Upgrades a plain connection, and refuses to send if the server cannot. `tls`: TLS from the start. `none`: In the clear. Only to this machine. |
| `username` | string |  | For signing in to it; left out, mail is sent without signing in. |

## `exports`

Where request logs are sent, and how. Each finished request is sent once it is on the record, to every destination it belongs to, with retries; see ARCHITECTURE.md §11.

| Field | Type | Default | Description |
|---|---|---|---|
| `allowed_destinations` | list of string | `[]` | URL prefixes that organizations' and teams' own destinations may send to. Empty allows none, so only instance administrators can add destinations: otherwise a tenant could aim the gateway at internal services. |
| `batch_size` | integer | `200` | The most events sent to a destination at once. |
| `claim_after_secs` | integer | `60` | How long another instance waits before taking over a batch an instance has stopped working on. |
| `destinations` | list of [object](#exportsdestinations) | `[]` | Destinations for every request. More, including teams' and organizations' own, can be added through the management API. |
| `flush_ms` | integer | `1000` | How long events wait for a batch to fill. |
| `max_backlog` | integer | `1000000` | How many events wait for the slowest destination before the oldest are dropped. |
| `retry_for_secs` | integer | `900` | How long a batch is retried before it is given up on and counted as dead-lettered. |

### `exports.destinations[]`

One place request logs go. The same shape is used in the file and through the management API.

| Field | Type | Default | Description |
|---|---|---|---|
| `azure` | [object](#cacheazure) |  | For `kind: azure`. |
| `datadog` | [object](#exportsdestinationsdatadog) |  | For `kind: datadog`. |
| `enabled` | boolean | `true` | Off keeps it configured but sends nothing. |
| `include_bodies` | boolean | `false` | Whether stored request and response bodies go too. They are there only when `usage.store_bodies` keeps them and the request did not ask to be left out. |
| `kind` | `webhook`, `otlp`, `s3`, `azure`, `langfuse`, `langsmith`, `datadog` | `"webhook"` | Where logs go; its settings are in the section of the same name. `webhook`: JSON batches POSTed to a URL, optionally signed. `otlp`: OpenTelemetry log records over OTLP/HTTP (protobuf). `s3`: Compressed JSON lines in an S3 bucket, or a store that speaks S3's API, such as GCS. `azure`: Compressed JSON lines in an Azure Blob Storage container. `langfuse`: Traces in Langfuse, through its ingestion API. `langsmith`: Runs in a LangSmith project. `datadog`: Structured log entries in Datadog. |
| `langfuse` | [object](#exportsdestinationslangfuse) |  | For `kind: langfuse`. |
| `langsmith` | [object](#exportsdestinationslangsmith) |  | For `kind: langsmith`. |
| `name` | string | `""` | Letters, digits, `-` and `_`; unique among the destinations of its owner. |
| `otlp` | [object](#exportsdestinationsotlp) |  | For `kind: otlp`. |
| `redact_identities` | boolean | `false` | Leaves out who asked: key, user and end-user identifiers and the client's address. |
| `s3` | [object](#caches3) |  | For `kind: s3`. |
| `webhook` | [object](#exportsdestinationswebhook) |  | For `kind: webhook`. |

#### `exports.destinations[].datadog`

Datadog's log intake.

| Field | Type | Default | Description |
|---|---|---|---|
| `api_key` | string | `""` | Kept secret like a password. |
| `endpoint` | string |  | In place of the site's intake, such as a Datadog Agent or Observability Pipelines worker. |
| `service` | string | `"llmvega"` | The `service` the entries are under; `llmvega` unless given. |
| `site` | string | `"datadoghq.com"` | The Datadog site: `datadoghq.com` (the default), `datadoghq.eu`, `us3.datadoghq.com`, `us5.datadoghq.com`, `ap1.datadoghq.com` or `ddog-gov.com`. |
| `tags` | list of string | `[]` | Added to every entry's tags, such as `env:prod`. |

#### `exports.destinations[].langfuse`

A Langfuse project, by its keys.

| Field | Type | Default | Description |
|---|---|---|---|
| `host` | string | `"https://cloud.langfuse.com"` | Langfuse's address: `https://cloud.langfuse.com` (the default), `https://us.cloud.langfuse.com` or your own. |
| `public_key` | string | `""` | The project's public key. |
| `secret_key` | string | `""` | Kept secret like a password. |

#### `exports.destinations[].langsmith`

A LangSmith project.

| Field | Type | Default | Description |
|---|---|---|---|
| `api_key` | string | `""` | Kept secret like a password. |
| `endpoint` | string | `"https://api.smith.langchain.com"` | LangSmith's API: `https://api.smith.langchain.com` (the default), `https://eu.api.smith.langchain.com` or your own. |
| `project` | string | `"default"` | The project runs are put in; `default` unless given. |

#### `exports.destinations[].otlp`

| Field | Type | Default | Description |
|---|---|---|---|
| `endpoint` | string | `""` | The collector's base URL; logs go to `<endpoint>/v1/logs`. |
| `headers` | map of string | `{}` | Sent with every batch, such as an API key header. Kept secret like a password. |

#### `exports.destinations[].webhook`

| Field | Type | Default | Description |
|---|---|---|---|
| `headers` | map of string | `{}` | Sent with every batch, such as an `authorization` header. Kept secret like a password. |
| `signing_secret` | string |  | Signs each batch: `x-llmvega-signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of "t.body">`. |
| `url` | string | `""` | Where batches are POSTed. |

## `files`

Files and batches.

| Field | Type | Default | Description |
|---|---|---|---|
| `batch_poll_secs` | integer | `30` | How often a running batch is looked at. |
| `max_bytes` | integer | `209715200` | The largest file accepted. |
| `retention_days` | integer | `30` | How long files, and batches with their results, are kept. |

## `focus`

A daily file of yesterday's costs in the FOCUS format (CSV), for FinOps tools that read from a bucket. Give `s3` or `azure`.

| Field | Type | Default | Description |
|---|---|---|---|
| `azure` | [object](#cacheazure) |  | Where the file is written: this or `s3`. |
| `hour_utc` | integer | `0` | The hour, in UTC, from which yesterday's file is written. The day's usage must be on the record by then. |
| `s3` | [object](#caches3) |  | Where the file is written: this or `azure`. |

## `guardrails[]`

One guardrail: built in, or a service speaking the webhook contract (ARCHITECTURE.md §10). The same shape is used in the file and through the management API.

| Field | Type | Default | Description |
|---|---|---|---|
| `breaker_cooldown_secs` | integer | `30` | See `breaker_failures`. |
| `breaker_failures` | integer | `5` | Failures within `breaker_window_secs` after which it is skipped (and `on_error` applies at once) for `breaker_cooldown_secs`. |
| `breaker_window_secs` | integer | `30` | See `breaker_failures`. |
| `builtin` | [object](#guardrailsbuiltin) |  | For a built-in guardrail: what it checks. |
| `cache_ttl_secs` | integer | `60` | How long a verdict is reused for the same text and the same caller; 0 reuses none. |
| `default_on` | boolean | `false` | Applies to every request, besides those it is attached to. |
| `enabled` | boolean | `true` | Off keeps it configured but never runs it. |
| `headers` | map of string | `{}` | Sent with every check, such as an `authorization` header. Kept secret like a password. |
| `kind` | `webhook`, `builtin` | `"webhook"` | `webhook` POSTs each check to `url`; `builtin` runs the checks in `builtin` inside the gateway. `webhook`: A service speaking the webhook contract: your own, or a third party's behind an adapter. `builtin`: Checks inside the gateway, with no network call: personal data, secrets, words, tools. |
| `models` | list of string | `[]` | Applies to requests for these model groups (may end in `*`), besides those it is attached to. |
| `name` | string | `""` | Letters, digits, `-` and `_`; unique. |
| `on_error` | `allow`, `block` | `"allow"` | What happens when it does not answer in time, fails, or is being skipped. `allow`: The request goes on as if it had been allowed. `block`: The request is refused. |
| `phases` | list of `pre_call`, `during_call`, `post_call`, `logging_only` | `["pre_call"]` | When it runs. |
| `signing_secret` | string |  | Signs each check: `x-llmvega-signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of "t.body">`. |
| `stream_mode` | `cut_off`, `hold` | `"cut_off"` | How a streamed answer is looked at after the call. `cut_off`: Text goes out as it arrives while each window is checked; a block ends the stream there. Nothing is held up, but what went before the window that failed has been sent. `hold`: Each window is held until it has been checked. Nothing that fails is sent, at the cost of the guardrail's time once per window. |
| `stream_window_chars` | integer | `500` | How much new text of a streamed answer makes a window. |
| `timeout_ms` | integer | `300` | How long a check is waited for. |
| `url` | string | `""` | For a webhook guardrail: where checks are POSTed. |

### `guardrails[].builtin`

The checks of a built-in guardrail; give at least one.

| Field | Type | Default | Description |
|---|---|---|---|
| `keywords` | [object](#guardrailsbuiltinkeywords) |  | Words or phrases of your own. |
| `pii` | [object](#guardrailsbuiltinpii) |  | Personal details, such as email addresses and card numbers. |
| `secrets` | [object](#guardrailsbuiltinsecrets) |  | Credentials, such as API keys and private keys. |
| `tools` | [object](#guardrailsbuiltintools) |  | Which tools a request may name. |

#### `guardrails[].builtin.keywords`

Words or phrases of your own, matched as whole words.

| Field | Type | Default | Description |
|---|---|---|---|
| `action` | `block`, `mask` | `"block"` | What a finding does. `block`: The request, or answer, is refused. `mask`: Replaced with a marker such as `[EMAIL]` or `[SECRET]`. |
| `case_sensitive` | boolean | `false` | Matches case exactly. |
| `words` | list of string | `[]` | Words or phrases to look for. |

#### `guardrails[].builtin.pii`

Personal data: `email`, `phone`, `credit_card`, `iban`, `us_ssn`, `ip_address`; empty means all.

| Field | Type | Default | Description |
|---|---|---|---|
| `action` | `block`, `mask` | `"block"` | What a finding does. `block`: The request, or answer, is refused. `mask`: Replaced with a marker such as `[EMAIL]` or `[SECRET]`. |
| `entities` | list of string | `[]` | What to look for: `email`, `phone`, `credit_card`, `iban`, `us_ssn` and `ip_address`. Empty looks for all of them. |

#### `guardrails[].builtin.secrets`

Secrets and credentials: cloud and API keys, private keys, JWTs.

| Field | Type | Default | Description |
|---|---|---|---|
| `action` | `block`, `mask` | `"block"` | What a finding does. `block`: The request, or answer, is refused. `mask`: Replaced with a marker such as `[EMAIL]` or `[SECRET]`. |

#### `guardrails[].builtin.tools`

Which tools a request may declare and an answer may call, by name. An empty `allow` allows any tool not denied.

| Field | Type | Default | Description |
|---|---|---|---|
| `allow` | list of string | `[]` | The only tools a request may name; empty allows any not denied. |
| `deny` | list of string | `[]` | Tools a request may not name. |

## `mcp_servers[]`

An MCP server whose tools the gateway offers, reached over streamable HTTP (`url`) or run as a local process speaking over its standard input and output (`command`).

| Field | Type | Default | Description |
|---|---|---|---|
| `allowed_tools` | list of string | `[]` | The only tools offered from it; empty offers all it lists. |
| `args` | list of string | `[]` | Arguments for `command`. |
| `available_to_all` | boolean | `false` | Whether every caller may use it without being granted it. |
| `command` | string |  | The program to run instead, with `args` and `env`. Only in this file, never through the API. |
| `cost_per_call` | string |  | What a call of any of its tools costs, in dollars, charged to the caller as a model call is. |
| `description` | string |  | What it is for, for people. |
| `env` | map of string | `{}` | Environment variables for `command`. |
| `headers` | map of string | `{}` | Sent with every request to a `url` server, such as an `authorization` header. |
| `name` *required* | string |  | Letters, digits, `-` and `_`, without `__`, which separates a server from its tool's name. |
| `timeout_ms` | integer | `30000` | How long a tool call may take. |
| `tool_costs` | map of string | `{}` | What a call of a particular tool costs, in place of `cost_per_call`. |
| `url` | string |  | Its streamable HTTP address. |

## `metrics`

| Field | Type | Default | Description |
|---|---|---|---|
| `bearer_token` | string |  | What a scraper must send as `Authorization: Bearer`. Required when enabled, unless `public`. |
| `enabled` | boolean | `false` | Serves `/metrics`. |
| `key_budget_gauges` | boolean | `false` | The spend and limit of each key's own budget, as gauges. Needs `key` in `labels`. |
| `labels` | list of `key`, `team`, `project`, `organization` |  | Requests, tokens and spend, also per these. |
| `public` | boolean | `false` | Serves `/metrics` to anyone who can reach it, for when the network is what protects it. |

## `model_groups[]`

| Field | Type | Default | Description |
|---|---|---|---|
| `access_groups` | list of string | `[]` | Named sets this model belongs to; an allow-list naming `group:<name>` covers all its models. |
| `cache` | [object](#model_groupscache) |  | How the response cache treats this model. |
| `deployments` *required* | list of [object](#model_groupsdeployments) |  | Where its requests go: one or more providers' models. |
| `description` | string |  | What it is for, shown in the model hub. |
| `name` *required* | string |  | Public model name clients request. May contain one `*` wildcard (`openai/*`). |

### `model_groups[].cache`

How the cache treats one model. A team's or a project's policy takes precedence over this.

| Field | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean |  | Whether this model's answers are cached; unset follows `cache`. |
| `mode` | `default_on`, `default_off` |  | `default_on`: Everything is cached unless it says otherwise. `default_off`: Only what asks with `use-cache`. |
| `ttl_secs` | integer |  | How long its answers are kept; unset follows `cache.ttl_secs`. |

### `model_groups[].deployments[]`

| Field | Type | Default | Description |
|---|---|---|---|
| `api_base` | string |  | Instead of the provider's own address, such as a proxy or a compatible server. |
| `api_key` | string |  | The provider's key, usually given as `${env:...}` or `${secret:...}`. |
| `api_version` | string |  | The API version, for providers that want one, such as Azure OpenAI. |
| `base_model` | string |  | The catalog name to price this as, where `model` is a name of your own (Azure deployments). |
| `credentials` | map of string | `{}` | Provider-specific credentials, e.g. `aws_access_key_id`, `aws_secret_access_key`, `aws_session_token`. Values support `${env:…}`. |
| `headers` | map of string | `{}` | Sent with every request to it. |
| `id` | string |  | Stable id; generated from group/provider/model/index when omitted. |
| `max_input_tokens` | integer |  | Context window; requests estimated to exceed it skip this deployment. |
| `max_parallel` | integer |  | The most requests in flight to it at once, likewise. |
| `mode` | `chat`, `embedding`, `rerank` |  | What a deployment serves; decides how health checks probe it. |
| `model` *required* | string |  | Provider model name; `*` substitutes the wildcard capture of the group name. |
| `order` | integer | `0` | Lower orders are tried first; higher orders only when all lower ones are unavailable. |
| `prices` | map of string or number |  | Prices for this deployment, such as `input_cost_per_token`, replacing the catalog's. |
| `provider` *required* | string |  | The provider's id, such as `openai`, `anthropic` or `groq`. An unknown one is refused. |
| `region` | string |  | Cloud region (AWS Bedrock, Vertex AI). |
| `rpm` | integer |  | The most requests a minute it is sent. At the limit, other deployments are used, or the request waits up to `routing.queue_timeout_ms`. |
| `stream_timeout_ms` | integer |  | In place of `routing.stream_timeout_ms`. |
| `tags` | list of string | `[]` | With `routing.enable_tag_filtering`, a request with tags goes only to deployments with one of them, and one without prefers deployments tagged `default`. |
| `timeout_ms` | integer |  | In place of `routing.timeout_ms`. |
| `tls` | [object](#model_groupsdeploymentstls) |  | An authority to trust and a client certificate to present, for a provider behind mutual TLS. |
| `tpm` | integer |  | The most tokens a minute it is sent, likewise. |
| `weight` | integer | `1` | Its share of requests, relative to the group's other deployments, where the strategy picks at random among them. |

#### `model_groups[].deployments[].tls`

TLS settings for calls to one deployment. Files are named only in the configuration file, never through the API.

| Field | Type | Default | Description |
|---|---|---|---|
| `ca_file` | string |  | PEM certificates to trust besides the system's, such as a private authority. |
| `cert_file` | string |  | PEM client certificate chain to present. |
| `key_file` | string |  | PEM private key of `cert_file`. |

## `model_hub`

The catalogue of models at `/admin/v1/model_hub`, and whether it is also served to anyone, signed in or not, at `/public/model_hub`.

| Field | Type | Default | Description |
|---|---|---|---|
| `hide` | list of string | `[]` | Models left out of the public catalogue, by name; `*` at the end matches any ending. |
| `public` | boolean | `false` | Serves the catalogue to anyone, without signing in. |

## `pass_through`

Routes that forward requests unchanged, adding the credentials and recording what they used.

| Field | Type | Default | Description |
|---|---|---|---|
| `max_request_bytes` | integer | `33554432` | The largest request body forwarded. |
| `routes` | list of [object](#pass_throughroutes) | `[]` | The routes. |

### `pass_through.routes[]`

One pass-through route: everything under `path` goes to the same place under the provider's API, or under `target`.

| Field | Type | Default | Description |
|---|---|---|---|
| `deployment` | string |  | The deployment whose address and credentials are used; the first of `provider` if not given. |
| `headers` | map of string | `{}` | Headers added to every request, such as a credential (`${env:...}`). Replace the caller's own. |
| `name` *required* | string |  | Names the route in records and in the `pass_through:<name>` scope. |
| `path` *required* | string |  | Where the route is served, such as `/openai`. |
| `provider` | string |  | A provider whose API this is; its credentials come from `deployment`. |
| `target` | string |  | For any other service: the base address requests go to. |
| `timeout_ms` | integer |  | Time allowed until the response starts. |

## `plugins[]`

A plugin: a webhook speaking `llmvega.plugin.v1`.

| Field | Type | Default | Description |
|---|---|---|---|
| `allow_admin` | boolean | `false` | `auth`: whether a credential it vouches for may have administrative scopes, by its own say or through the key it names. Without this they are taken away. |
| `cache_secs` | integer | `60` | `auth`: how long an answer is kept for the same credential. 0 asks every time. |
| `default_scopes` | list of string | `["inference"]` | `auth`: the scopes of a user it names when it names none of ours. |
| `headers` | map of string | `{}` | Sent with every call, such as an `authorization` header. |
| `hooks` *required* | list of `auth`, `route`, `pre_call`, `post_call`, `log` |  | Where in a request it is called. |
| `identity` | [object](#pluginsidentity) |  | `auth`: how a user it names is found, or created, as for a JWT. |
| `include_bodies` | boolean | `false` | `log`: whether stored request and response bodies are sent too. |
| `models` | list of string | `[]` | Models (`*` at the end matches any ending) whose requests it sees; empty is every model. Not for `auth`, which comes before any model is known. |
| `name` *required* | string |  | Letters, digits, `-` and `_`. |
| `on_error` | `deny`, `allow` | `"deny"` | For `route`, `pre_call` and `post_call`. An auth plugin that fails always refuses. `deny`: The request is refused. `allow`: The request goes on as if the plugin had let it through. |
| `signing_secret` | string |  | Signs every call: `x-llmvega-signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of "t.body">`. |
| `timeout_ms` | integer | `2000` | How long a call may take. |
| `url` *required* | string |  | Where calls are POSTed. |

### `plugins[].identity`

How a provider's identities map to users and roles here.

| Field | Type | Default | Description |
|---|---|---|---|
| `allowed_email_domains` | list of string | `[]` | Only these email domains may sign in; empty allows any. |
| `auto_provision` | boolean | `false` | Create a user on first sign-in; otherwise the account must already exist. |
| `email_claim` | string | `"email"` | The claim holding the user's email address. |
| `groups_claim` | string | `"groups"` | The claim holding their groups, for `role_mappings` and `team_mappings`. |
| `role_mappings` | list of [object](#pluginsidentityrole_mappings) |  | Members of a group are given a role. |
| `team_mappings` | list of [object](#pluginsidentityteam_mappings) |  | Members of a group belong to a team, for as long as the provider says so. |
| `trust_unverified_email` | boolean | `false` | Link accounts by email even when the provider does not assert `email_verified`. Only for a provider that verifies every address itself: otherwise anyone who registers someone else's address there can take over their account. |

#### `plugins[].identity.role_mappings[]`

Members of `group` hold `role` at the scope, for as long as the provider says so.

| Field | Type | Default | Description |
|---|---|---|---|
| `group` *required* | string |  | The provider's group. |
| `role` *required* | string |  | The role given. |
| `scope_id` | string |  | The organization's, team's or project's id; none for `instance`. |
| `scope_type` *required* | string |  | `instance`, `organization`, `team` or `project`. |

#### `plugins[].identity.team_mappings[]`

| Field | Type | Default | Description |
|---|---|---|---|
| `group` *required* | string |  | The provider's group. |
| `team_id` *required* | string |  | The team's id. |

## `pricing`

How the prices in the catalog become what requests are charged.

| Field | Type | Default | Description |
|---|---|---|---|
| `block_unpriced` | boolean | `false` | Refuse requests for models with no known price, so nothing runs up unrecorded spend. |
| `discounts` | map of string or number |  | Provider id, or `*` for the rest, to the fraction taken off (`0.1` is 10% off). |
| `margins` | map of string or number |  | Provider id, or `*` for the rest, to the fraction added after any discount. |

## `prompts[]`

A prompt written in the configuration file, inline or in a dotprompt file.

| Field | Type | Default | Description |
|---|---|---|---|
| `description` | string |  | What it is for, for people. |
| `file` | string |  | A dotprompt file to read the prompt from instead, relative to the working directory. |
| `messages` | list of [object](#promptsmessages) | `[]` | Its messages, with `{{name}}` where a variable goes. |
| `model` | string |  | The model used when a request names none. |
| `name` *required* | string |  | Letters, digits, `-` and `_`: what requests name as `prompt_id`. |
| `parameters` | map | `{}` | Defaults for the request, such as `temperature`; what a request sets itself wins. |

### `prompts[].messages[]`

One message of a template.

| Field | Type | Default | Description |
|---|---|---|---|
| `content` *required* | string |  | Text, with `{{name}}` where a variable goes. |
| `role` *required* | string |  | `system`, `developer`, `user` or `assistant`. |

## `rate_limits`

How rate limits behave. The limits themselves are managed through `/admin/v1/rate_limits`.

| Field | Type | Default | Description |
|---|---|---|---|
| `expected_instances` | integer | `1` | How many instances share each limit, for `on_redis_down: local`. |
| `on_redis_down` | `local`, `open`, `closed` |  | What limits do while Redis cannot be reached. `local`: Each instance enforces its share of each limit by itself. `open`: Nothing is limited until Redis returns. `closed`: Requests under a limit are refused until Redis returns. |
| `output_reservation` | number | `0.5` | The share of `max_tokens` reserved on the way in, on top of the estimated prompt. |
| `parallel_lease_secs` | integer | `900` | How long a parallel slot lasts if its holder never gives it back. Should exceed the longest request. |
| `saturation` | number | `0.9` | How full a model counts as busy, for `best_effort` and `dynamic` limits. |

## `redis`

| Field | Type | Default | Description |
|---|---|---|---|
| `namespace` | string | `"llmvega"` | Key namespace, so several deployments can share one Redis. |
| `url` *required* | string |  | `redis://` or `rediss://` URL (Redis or Valkey). |

## `responses`

The stateful Responses API. Off by default, because turning it on keeps conversation content.

| Field | Type | Default | Description |
|---|---|---|---|
| `retention_days` | integer | `30` | Days until a stored response is deleted. |
| `store` | boolean | `false` | Store responses in the database, enabling `previous_response_id` on every provider, and `GET`/`DELETE /v1/responses/{id}`. Clients opt out per request with `store: false`. |

## `routing`

| Field | Type | Default | Description |
|---|---|---|---|
| `allowed_fails` | integer | `3` | Deployment failures per minute tolerated before a cooldown. |
| `allowed_fails_policy` | map of integer | `{}` | `allowed_fails` per error code. |
| `content_policy_fallbacks` | map of list of string | `{}` | Like `fallbacks`, for requests a provider refuses on content grounds. A group without an entry here uses `fallbacks`. |
| `context_window_fallbacks` | map of list of string | `{}` | Like `fallbacks`, for requests too long for the group. A group without an entry here uses `fallbacks`. |
| `cooldown_secs` | number | `60.0` | How long a deployment is taken out of rotation once it fails more than `allowed_fails` times in a minute. Doubles after each failed recovery probe, up to `max_cooldown_secs`. |
| `default_fallbacks` | list of string | `[]` | Fallbacks for any group without its own list. |
| `enable_tag_filtering` | boolean | `false` | Route by request tags (`metadata.tags` or the `x-llmvega-tags` header). |
| `fallbacks` | map of list of string | `{}` | A model group to the groups tried in turn when it fails. |
| `half_open_probes` | integer | `1` | Concurrent probe requests allowed when a cooldown ends. |
| `health_check` | [object](#routinghealth_check) |  | Probing deployments in the background. |
| `latency_buffer` | number | `0.1` | Latency-based routing picks randomly among deployments within this fraction of the fastest. |
| `max_backoff_ms` | integer | `10000` | The longest wait between retries. |
| `max_cooldown_secs` | number | `600.0` | Cooldowns double after each failed recovery probe, up to this limit. |
| `max_fallbacks` | integer | `5` | The most fallback groups tried for one request. |
| `model_group_alias` | map of string or object | `{}` | Other names for model groups, which callers may use in their place. |
| `num_retries` | integer | `2` | Extra attempts after the first, within a model group. |
| `queue_timeout_ms` | integer | `0` | How long a request may wait for capacity when every deployment is at its limit. |
| `retry_backoff_ms` | integer | `500` | The wait before the first retry, doubling with each one after, with jitter, up to `max_backoff_ms`. A provider's `Retry-After` is waited for too, up to the same limit. |
| `retry_policy` | map of integer | `{}` | Retry counts per error code (`rate_limited`, `timeout`, …) overriding `num_retries`. |
| `seed` | integer |  | Seed for routing randomness (tests and reproducible benchmarks). |
| `strategy` | `simple-shuffle`, `round-robin`, `least-busy`, `latency-based`, `usage-based`, `cost-based` | `"simple-shuffle"` | `simple-shuffle`: At random, by `weight`. `round-robin`: Each in turn, shared across instances through `redis`. `least-busy`: The one with the fewest requests in flight. `latency-based`: The fastest lately (to the first token, when streaming), at random among those within `latency_buffer` of it. `usage-based`: The one that has used the fewest tokens this minute. `cost-based`: The cheapest deployment by its price per token. |
| `stream_timeout_ms` | integer | `120000` | How long a stream may go quiet, for deployments without a `stream_timeout_ms` of their own. |
| `timeout_ms` | integer | `600000` | How long a call to a deployment may take, for deployments without a `timeout_ms` of their own. |
| `total_timeout_ms` | integer | `0` | How long a request may take in all, retries and fallbacks included; 0 sets no limit. |

### `routing.health_check`

| Field | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `false` | Probe every deployment periodically. Each probe is a minimal real request. |
| `exclude_unhealthy` | boolean | `true` | Route around deployments whose latest check failed. |
| `interval_secs` | integer | `300` | How often each deployment is probed. |
| `timeout_ms` | integer | `30000` | How long a probe may take. |

## `search_tools[]`

A web search service offered at `/v1/search`.

| Field | Type | Default | Description |
|---|---|---|---|
| `api_base` | string |  | Instead of the service's own address (and required for `searxng`). |
| `api_key` | string |  | The service's key; `searxng` needs none. |
| `available_to_all` | boolean | `false` | Whether every caller may use it without being granted it. |
| `cost_per_query` | string |  | What one search costs, in dollars, recorded against the caller and their budgets. |
| `description` | string |  | What it is for, for people. |
| `engine_id` | string |  | Google's programmable search engine id (`cx`), for `google_pse`. |
| `name` *required* | string |  | Letters, digits, `-` and `_`; what callers name in `search_tool_name`. |
| `provider` *required* | string |  | One of [`SEARCH_PROVIDERS`]. |
| `timeout_ms` | integer | `30000` | How long a search may take. |

## `secret_managers[]`

One secret manager. Its own settings may use `${env:...}` but not `${secret:...}`.

| Field | Type | Default | Description |
|---|---|---|---|
| `aws` | [object](#secret_managersaws) |  | For `kind: aws_secrets_manager`. |
| `aws_kms` | [object](#secret_managersaws_kms) |  | For `kind: aws_kms`. |
| `azure` | [object](#secret_managersazure) |  | For `kind: azure_key_vault`. |
| `conjur` | [object](#secret_managersconjur) |  | For `kind: cyberark_conjur`. |
| `custom` | [object](#secret_managerscustom) |  | For `kind: custom`. |
| `google` | [object](#secret_managersgoogle) |  | For `kind: google_secret_manager`. |
| `google_kms` | [object](#secret_managersgoogle_kms) |  | For `kind: google_kms`. |
| `kind` *required* | `hashicorp_vault`, `aws_secrets_manager`, `google_secret_manager`, `azure_key_vault`, `google_kms`, `aws_kms`, `cyberark_conjur`, `custom` |  | Which manager it is; its settings are in the section named below. `hashicorp_vault`: HashiCorp Vault's key/value engine. `aws_secrets_manager`: AWS Secrets Manager. `google_secret_manager`: Google Secret Manager. `azure_key_vault`: Azure Key Vault. `google_kms`: Google Cloud KMS: a reference's name is a ciphertext, which the key decrypts. `aws_kms`: AWS KMS: a reference's name is a ciphertext, which KMS decrypts. `cyberark_conjur`: CyberArk Conjur (Secrets Manager, Self-Hosted or Cloud), signed in to with a host's API key. `custom`: A secret store of your own, behind a small HTTP API (see [`CustomSecretManagerConfig`]). |
| `name` *required* | string |  | What references call it: letters, digits, `-` and `_`. |
| `refresh_secs` | integer | `300` | How often secrets in deployments' credentials are read again. 0 reads them only at start. |
| `timeout_ms` | integer | `10000` | Time allowed for each call to the manager, including signing in. |
| `vault` | [object](#secret_managersvault) |  | For `kind: hashicorp_vault`. |

### `secret_managers[].aws`

AWS Secrets Manager. Credentials are found as for a Bedrock deployment: these `credentials`, then the `AWS_*` variables, a shared profile, a web identity or the instance's role.

| Field | Type | Default | Description |
|---|---|---|---|
| `credentials` | map of string | `{}` | Credentials, as a Bedrock deployment takes them. Left out, those where the gateway runs. |
| `endpoint` | string |  | Instead of `https://secretsmanager.<region>.amazonaws.com`, such as a VPC endpoint. |
| `region` *required* | string |  | The secrets' region. |

### `secret_managers[].aws_kms`

AWS KMS. `${secret:NAME:CIPHERTEXT}` is the base64 of a ciphertext blob, such as `aws kms encrypt` prints. Credentials as for AWS Secrets Manager.

| Field | Type | Default | Description |
|---|---|---|---|
| `credentials` | map of string | `{}` | Credentials, as a Bedrock deployment takes them. Left out, those where the gateway runs. |
| `endpoint` | string |  | Instead of `https://kms.<region>.amazonaws.com`, such as a VPC endpoint. |
| `key_id` | string |  | The key that must have made each ciphertext; any key KMS allows otherwise. |
| `region` *required* | string |  | The key's region. |

### `secret_managers[].azure`

Azure Key Vault. Signs in with a client secret when one is given (`credentials` or the `AZURE_*` variables), and otherwise with the machine's managed identity.

| Field | Type | Default | Description |
|---|---|---|---|
| `credentials` | map of string | `{}` | `azure_tenant_id`, `azure_client_id` and `azure_client_secret`. Left out, the `AZURE_*` variables or the machine's managed identity. |
| `vault_url` *required* | string |  | Such as `https://my-vault.vault.azure.net`. |

### `secret_managers[].conjur`

CyberArk Conjur. A reference's name is a variable id such as `prod/llm/openai`; `@VERSION` is a version number.

| Field | Type | Default | Description |
|---|---|---|---|
| `account` *required* | string |  | The Conjur account (`conjur` for Conjur Cloud). |
| `api_key` *required* | string |  | Its API key. |
| `login` *required* | string |  | The host or user signing in, such as `host/llmvega`. |
| `url` *required* | string |  | Such as `https://conjur.example.com` (for Conjur Cloud, `https://TENANT.secretsmgr.cyberark.cloud/api`). |

### `secret_managers[].custom`

A secret store of your own. The gateway calls: - `GET {url}/secrets/{name}` (with `?version=V` for `@V`): `200` with `{"value": "..."}`, or `404` when there is no such secret. - `PUT {url}/secrets/{name}` with `{"value": "..."}` to store one, for key storage. Each request carries `headers`, which is where its credentials go.

| Field | Type | Default | Description |
|---|---|---|---|
| `headers` | map of string | `{}` | Sent with every request, such as an `authorization` header. |
| `url` *required* | string |  | The service's address. |

### `secret_managers[].google`

Google Secret Manager. Credentials are found as for a Vertex AI deployment, with `google_credentials` in place of `vertex_credentials`.

| Field | Type | Default | Description |
|---|---|---|---|
| `credentials` | map of string | `{}` | Credentials, as a Vertex AI deployment takes them. Left out, those where the gateway runs. |
| `endpoint` | string |  | Instead of `https://secretmanager.googleapis.com`, such as a regional endpoint. |
| `project` *required* | string |  | The project holding the secrets. |

### `secret_managers[].google_kms`

Google Cloud KMS. `${secret:NAME:CIPHERTEXT}` is the base64 of what `gcloud kms encrypt` wrote, decrypted with `key` when the configuration is read. Credentials as for Google Secret Manager.

| Field | Type | Default | Description |
|---|---|---|---|
| `credentials` | map of string | `{}` | Credentials, as a Vertex AI deployment takes them. Left out, those where the gateway runs. |
| `endpoint` | string |  | Instead of `https://cloudkms.googleapis.com`. |
| `key` *required* | string |  | `projects/P/locations/L/keyRings/R/cryptoKeys/K`. |

### `secret_managers[].vault`

HashiCorp Vault (or OpenBao), through a key/value secrets engine.

| Field | Type | Default | Description |
|---|---|---|---|
| `address` *required* | string |  | Such as `https://vault.example.com:8200`. |
| `approle` | [object](#secret_managersvaultapprole) |  | Signs in with AppRole. |
| `ca_file` | string |  | PEM file of a certificate authority to trust for the Vault server, besides the usual ones. |
| `kubernetes` | [object](#secret_managersvaultkubernetes) |  | Signs in with the pod's Kubernetes service account. |
| `kv_version` | integer | `2` | 1 or 2: the key/value engine's version. Version 2 keeps versions of each secret. |
| `mount` | string | `"secret"` | Where the key/value engine is mounted. |
| `namespace` | string |  | Vault Enterprise namespace, sent as `X-Vault-Namespace`. |
| `token` | string |  | Exactly one way to sign in: a token, AppRole or Kubernetes. |

#### `secret_managers[].vault.approle`

| Field | Type | Default | Description |
|---|---|---|---|
| `mount` | string | `"approle"` | Where the AppRole method is mounted. |
| `role_id` *required* | string |  | The role id. |
| `secret_id` *required* | string |  | The secret id. |

#### `secret_managers[].vault.kubernetes`

Signs in with the pod's service account token.

| Field | Type | Default | Description |
|---|---|---|---|
| `jwt_file` | string | `"/var/run/secrets/kubernetes.io/serviceaccount/token"` | The service account token. |
| `mount` | string | `"kubernetes"` | Where the Kubernetes method is mounted. |
| `role` *required* | string |  | The Vault role to sign in as. |

## `secrets`

To replace a key: add the new one everywhere and make it `active`, run `llmvega rotate-secrets`, then remove the old one. Every instance must hold the new key before the command runs.

| Field | Type | Default | Description |
|---|---|---|---|
| `active` *required* | string |  | Which key new values use. |
| `keys` *required* | map of string |  | Key name to key material: at least 32 random characters, from outside the database. |

## `server`

| Field | Type | Default | Description |
|---|---|---|---|
| `debug_headers` | boolean | `false` | Emit `x-llmvega-transform-warnings` headers describing lossy translations. |
| `environment` | `production`, `development` |  | `production` (the default) refuses to start with example or placeholder secrets and with authentication turned off; `development` only warns about them. |
| `host` | string | `"0.0.0.0"` | The address to listen on. |
| `hsts_max_age_secs` | integer |  | `Strict-Transport-Security` lifetime in seconds. Sent for a year by default when `tls` is set; set it where a proxy in front ends TLS. `0` sends none. |
| `max_in_flight` | integer |  | The most data-plane requests (streams included) served at once on this instance; past it a request is answered 503 with `Retry-After` at once. Unset sets no limit. |
| `port` | integer | `4000` | The port to listen on. |
| `public_url` | string |  | The address people reach this gateway at, for links in emails and sign-in prompts. |
| `request_body_limit_mb` | integer | `32` | The largest request body accepted, in megabytes. |
| `shutdown_grace_secs` | integer | `30` | Seconds to wait for in-flight requests (including streams) on shutdown. |
| `tenant_networks` | list of string | `[]` | Private networks (CIDRs) that an organization's MCP servers and search tools may reach, besides the public internet. Empty, they reach the public internet only. Never the cloud metadata service. The instance's own servers and tools may be on any network. |
| `tls` | [object](#servertls) |  | Serve HTTPS with this certificate and key, read again when the files change. |
| `trusted_proxies` | list of string | `[]` | Proxies (CIDRs) whose `X-Forwarded-For` is believed when working out a client's address. |

### `server.tls`

The certificate the gateway serves HTTPS with.

| Field | Type | Default | Description |
|---|---|---|---|
| `cert_file` *required* | string |  | PEM certificate chain, the gateway's own certificate first. |
| `key_file` *required* | string |  | PEM private key (PKCS#8, PKCS#1 or SEC1). |
| `reload_secs` | integer | `60` | How often, in seconds, the files are checked for a new certificate. |

## `team_models`

Models teams add with their own credentials. A team's administrator chooses where the gateway sends requests and what it presents, so what they may choose is limited here.

| Field | Type | Default | Description |
|---|---|---|---|
| `allowed_api_bases` | list of string | `[]` | Base URLs they may name, by prefix. Empty allows none, so requests go only to each provider's public address: otherwise they could aim the gateway at internal services. |
| `allowed_providers` | list of string | `[]` | Providers they may use; empty allows any. |
| `enabled` | boolean | `true` | Lets team administrators add models with their own credentials. |

## `tracing`

| Field | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `false` | Sends traces. |
| `otlp_endpoint` | string |  | Where spans go, as OTLP over HTTP, such as `http://collector:4318/v1/traces`. |
| `otlp_headers` | map of string | `{}` | Headers sent with them, for a collector that wants a credential. |
| `propagate_upstream` | boolean | `false` | Sends `traceparent` to providers, which tells them this request's trace id. |
| `sample_ratio` | number | `1.0` | The share of traces kept that did not arrive already sampled, from 0 to 1. |
| `service_name` | string | `"llmvega"` | The `service.name` spans carry. |

## `usage`

Recording what requests did (needs `database`). With `redis` events go through a stream, so a database outage holds them there; without it they go straight to the database.

| Field | Type | Default | Description |
|---|---|---|---|
| `allow_no_log` | boolean | `true` | Lets a request ask not to have its bodies stored or its error message kept, with `x-llmvega-no-log` or `metadata.no_log`. Its usage and cost are recorded either way. |
| `batch_size` | integer | `500` | The most usage events written at once. |
| `body_max_bytes` | integer | `65536` | The most kept of each body, which past this is cut short and says so. |
| `body_retention_days` | integer |  | Days to keep stored bodies, when that is less than the log they belong to. |
| `claim_after_secs` | integer | `60` | Seconds before another writer takes over a batch that was read but never acknowledged. |
| `daily_retention_days` | integer |  | Days of daily totals to keep. By default they are kept indefinitely. |
| `export_max_bytes` | integer | `67108864` | The largest export allowed, which is held in the database until it is removed after 7 days. |
| `flush_ms` | integer | `250` | How often recorded usage is written out, at the latest. |
| `log_retention_days` | integer | `90` | Days of request logs to keep. |
| `redact_fields` | list of string | `[]` | More field names to redact from stored bodies, on top of those that name secrets. |
| `store_bodies` | boolean | `false` | Keeps what was asked and answered with each request log. Off by default, because it puts conversations in the database, unencrypted, for as long as the log is kept. |
| `store_error_messages` | boolean | `false` | Keeps the message of a failed request on its log entry. Off by default, because a provider's error can quote the prompt. Whatever looks like a credential is removed first. |
| `wal_dir` | string | `"llmvega-usage-wal"` | Where events wait when the way out is down. Must be on disk that outlasts a restart, or events from an outage are lost with the machine. |

## `vector_stores`

Vector stores.

| Field | Type | Default | Description |
|---|---|---|---|
| `embedding_model` | string |  | The model group a store embeds with when its maker names none. |
| `ocr_model` | string |  | The model group (an OCR model, such as Mistral's) that reads PDFs and images added to a store; without it only text files can be added. |
