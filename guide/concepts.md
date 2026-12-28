# Concepts

How LLMVega thinks about models, requests and the people making them. [Getting
started](getting-started.md) sets up a gateway; this page explains what its pieces are. Every
setting named here is in the [configuration reference](reference/configuration.md).

## Model groups and deployments

A client asks for a **model group** by name. A group has one or more **deployments**, each a
provider's model with the credentials to call it. One group can spread its requests across several
deployments, such as the same model on OpenAI and on Azure OpenAI, or several Azure regions:

```yaml
model_groups:
  - name: gpt-4o
    deployments:
      - {provider: openai, model: gpt-4o}
      - {provider: azure, model: gpt4o-prod, base_model: gpt-4o, api_base: "https://my-resource.openai.azure.com"}
```

- A group's name may hold one `*`, and its deployments' `model` the same `*`, so that `openai/*`
  serves every OpenAI model by its own name.
- `routing.model_group_alias` gives a group other names, and a key's `aliases` give names of its
  own to that key's callers.
- `access_groups` put groups into named sets, which allow-lists name as `group:<name>`.
- Besides the configuration file, administrators can add deployments while the gateway runs
  (`llmvega stored-models`), and a team can add models with its own credentials, which only that
  team can use (`llmvega teams models`).

## Routing

For each request, the router picks one of the group's deployments:

- It leaves out those that are cooling down after failures, failing their health checks (with
  `routing.health_check`), too small for the request (`max_input_tokens`), or at their `rpm`, `tpm`
  or `max_parallel`. With `routing.enable_tag_filtering`, it also leaves out those without one of
  the request's tags.
- Of what remains, it takes the lowest `order`, and then picks by `routing.strategy`: at random by
  `weight` (the default), in turn, the least busy, the fastest lately, the least used this minute,
  or the cheapest.

When a deployment fails:

- An error that another deployment might not have, such as a rate limit, a timeout or a
  provider's outage, is **retried**, up to `routing.num_retries` more times, after a backoff
  (`retry_backoff_ms`, doubling, and at least the provider's `Retry-After`). A retry may go to
  another deployment of the group.
- A deployment that fails more than `allowed_fails` times in a minute **cools down** for
  `cooldown_secs`, and is then tried again by a single request.
- When the group's retries run out, the request **falls back** to the groups named in
  `routing.fallbacks`, in turn. A request too long for the group goes to `context_window_fallbacks`
  instead, and one a provider refused on content grounds to `content_policy_fallbacks`, when those
  name the group.
- An error that would happen anywhere, such as a malformed request, is returned at once.

The [error reference](reference/errors.md) says which errors are retried and which fall back. Every
response says what happened, in `x-llmvega-model-group`, `x-llmvega-deployment-id`,
`x-llmvega-attempts` and, after a fallback, `x-llmvega-fallbacks`.

`routing.timeout_ms` limits one call to a deployment, `routing.stream_timeout_ms` how long a stream
may go quiet, and `routing.total_timeout_ms` the whole request, retries and fallbacks included.

## Who is asking

Every request is made with a **key**. The master key, from the configuration, can do anything and
is meant for getting started; everything else uses keys made through the management API, the
dashboard or the `llmvega` command line. A key can belong to:

- a **user**, a person who signs in to the dashboard;
- a **team**, and within it a **project**;
- an **organization**, which holds teams.

A key belongs to the person who made it unless made with `--service-account`, which makes it its
team's, project's or organization's own, so that it outlives the people who made it.

People's rights come from **roles** bound to them for the whole instance, an organization, a
team or a project: **Owner** (everything, including handing out roles), **Admin** (keys, members,
projects and settings), **Developer** (making and using keys) and **Viewer** (read only), and custom
roles made of the same permissions.

A request can also name its **customer**, the end user of your application, in the
`x-llmvega-end-user-id` header, the body's `user` or `metadata.user_id`. Customers can have
budgets and rate limits of their own, and appear in the usage reports, without keys of their own.

## Which models a key may use

A key, its user, project, team and organization can each have a list of models (`--models`,
entries may end in `*` or name `group:<name>`). A key may use the models allowed by **every** list
that is set; a list left empty allows everything. So a team limited to `gpt-4o-mini` and `claude`
limits all its keys to those two, whatever each key's own list says:

```sh
llmvega teams create --name search --models gpt-4o-mini,claude
llmvega keys create --name search-api --team-id <team id> --service-account
```

A fallback is subject to the same lists: a request falls back only to groups its key may use.

## Budgets

A budget is an amount of money over a period, applied to anything that spends:

```sh
llmvega budgets create --name search-monthly --max-budget 100 --soft-budget 80 --duration 1mo
llmvega budgets assignments create <budget id> --entity-type team --entity-id <team id>
```

- It can apply to a key, a user, a team, a member of a team, a project, an organization, a member
  of an organization, a customer or a tag, which are then refused once it is spent; or to a
  provider, a deployment or an access group, whose deployments the router then leaves out. One
  budget can apply to many of them, each counted on its own.
- `--model` limits only that model, and `--fallback-model` sends requests to another model instead
  of refusing them once the budget is spent.
- `--duration` resets it every `12h`, `1d`, `7d`, `2w`, `1mo` or `1y`, at midnight or the start of
  the month in its `--timezone`. Without one, it never resets.
- At `--soft-budget`, the people in `budgets.alert_emails` are told, and nothing is refused.
- Once a budget is spent, requests it applies to are refused with `budget_exceeded`, HTTP 429
  (or 402, with `budgets.exceeded_status`). With `budgets.throttle_from`, requests are slowed down
  as the budget runs low instead of stopping all at once.

Every applicable budget is checked before a request is sent. Each request's cost is in
`x-llmvega-response-cost`, worked out from the price catalog or a deployment's own `prices`.

## Rate limits

A rate limit applies to the same callers as a budget (keys, users, teams and their members,
projects, organizations and their members, customers and tags), and can count requests a
minute (`--rpm`), tokens a minute and a day (`--tpm`, `--tpd`), requests at once
(`--max-parallel`), and requests in one session (`--max-session-requests`):

```sh
llmvega rate-limits create --entity-type key --entity-id <key id> --rpm 60
```

- `--limit-type guaranteed`, the default, refuses at the limit with `rate_limited`, HTTP 429 and a
  `Retry-After`. `best_effort` lets a caller past its limit while the model has room, and `dynamic`
  shares a busy model among those using it, by `--priority-weight`.
- With more than one instance of the gateway, limits are counted in Redis (`redis`), so that they
  hold across all of them; `rate_limits.on_redis_down` says what happens when Redis cannot be
  reached.

A deployment's own `rpm` and `tpm` are different: they are a provider's limits, which the router
routes around, rather than limits on callers.

## Guardrails

A guardrail looks at a request, an answer or both, and allows it, blocks it, or masks parts of it.
Built-in guardrails find personal details, secrets, words of your own and tools that are not
allowed, with no network call. A webhook guardrail is a service of your own, or a vendor's behind
an adapter, called over HTTP.

- `phases` say when it runs: `pre_call`, before the request goes to the model; `during_call`,
  alongside it; `post_call`, on the answer, including streamed ones; or, for built-in guardrails,
  `logging_only`, which masks what it finds in what is logged and exported, and never touches the
  request.
- It applies to every request with `default_on`, to some models with `models`, to the keys, teams,
  projects, organizations, models or tags it is attached to, and to requests that name it
  themselves (the `guardrails` field or the `x-llmvega-guardrails` header). A request can add
  guardrails, never remove one.
- `on_error` says whether a request goes on (`allow`, the default) or is refused (`block`) when a
  guardrail fails or does not answer in time.

What each guardrail decided is in the request log and in `x-llmvega-guardrails`.

## Caching

The response cache is off until `cache.enabled` is set. It returns a stored answer only to a
request that is exactly the same, never to one that is merely similar.

- Answers are kept apart by team (or key, or user, without a team), so one tenant never gets
  another's, unless `cache.shared_namespace` says otherwise.
- A cached answer is still checked against the caller's access, budgets and rate limits, costs
  nothing, and is marked `x-llmvega-cache-hit: true`.
- A request can say how it wants the cache used, in its `cache` field or the `x-llmvega-cache`
  header (`no-cache`, `no-store`, `ttl=60`, `s-maxage=600`, `namespace=…`, `use-cache`), and a key's
  `allowed_cache_controls` can restrict that.
- It is kept in memory, on disk, in Redis, S3 or Azure Blob Storage (`cache.backend`), encrypted
  outside the gateway's memory.

## The request log

Every request is recorded with who made it, which model and deployment answered, its tokens,
cost, time and outcome, found by its `x-llmvega-call-id`. What was asked and answered is kept
only when `usage.store_bodies` says so (by default it is not), or a key or team asks for it, and a
request can ask not to be logged with `x-llmvega-no-log: true`. Records can be exported to your
own systems with `exports`.
