# Troubleshooting

What to look at when a call fails or the gateway does not start. For a deployment that is
misbehaving in production, the [runbooks](../operations/runbooks.md) go by alert instead.

## Start with the call id

Every response carries `x-llmvega-call-id`, failed ones too. It finds the request in the request
log:

```sh
llmvega requests get <call id>
```

That shows the key, the model group, the deployment that answered, the attempts and fallbacks,
the error code, how long it took and what it cost. The error's message is kept only with
`usage.store_error_messages: true`, and what was asked and answered only with
`usage.store_bodies: true`; both are off by default. Requests are written out within
`usage.flush_ms` (250 ms) of finishing, so a request a moment old may not be there yet.

The same is on the dashboard's Logs page. With tracing on, the entry's `trace_id` finds the
request's spans in your tracing backend. The gateway's own log says more with `LV_LOG=debug`, or for
one part of it (`LV_LOG=info,lv_router=debug`), and `LV_LOG_FORMAT=json` writes one JSON object a
line, for a log collector.

## The gateway does not start

Run the same configuration through the check first:

```sh
llmvega check -c llmvega.yaml
```

It reads the file, fills in `${env:…}` and `${secret:…}`, refuses unknown fields and connects to
what the gateway would use: PostgreSQL, Redis and the secret managers. So it needs them to be
reachable, and AWS credentials when `database.aws_iam` is set. It changes nothing: a database a
release behind is reported with the number of migrations it needs, which `llmvega migrate` applies.
It prints the first problem it finds. The usual ones:

- **An example or placeholder secret.** With `server.environment: production`, the default, the
  gateway refuses secrets that look copied from an example. Make them with `llmvega setup init`, or
  `openssl rand -hex 32`.
- **An environment variable that is not set.** `${env:NAME}` with nothing in `NAME` is an error;
  `${env:NAME:-default}` gives a default.
- **The database.** The URL, the password, or a role that may not connect.
- **The port is taken.** Another process has `server.port` (4000).

## Calls are refused before reaching a provider

These come back at once, usually without `x-llmvega-attempts`, since no deployment was called.

| Answer | Code | Usually |
|---|---|---|
| 401 | `authentication_failed` | No key, or the key is unknown, expired or blocked. The key goes in `Authorization: Bearer`, `x-api-key` or `x-goog-api-key`, as the SDK sends it. |
| 403 | `permission_denied` | The key, its team or its customer may not use that model, or the caller's address or end user is blocked. `GET /v1/models` with the key lists the models it may use. |
| 404 | `not_found` | The model is not the name of a model group or an alias. Callers ask for `model_groups` names, not the provider's model names. |
| 429 | `rate_limited` | A rate limit on the key, user, team or another scope. `Retry-After` says when. `llmvega rate-limits usage <id>` shows what is in use. |
| 429 or 402 | `budget_exceeded` | A budget is used up. The message names it; it resets at the end of its period. |
| 400 | `content_policy_violation` | A guardrail blocked it. The message names the guardrail, and `x-llmvega-guardrails` says what each one decided. |

A 404 on every call, whatever the model, is usually the SDK's address. The OpenAI SDK takes the
gateway's address with `/v1` (`http://localhost:4000/v1`). The Anthropic SDK takes it without
(`http://localhost:4000`). Google's SDK takes it without, and `api_version="v1beta"`. The
[examples](../examples/README.md) show each.

## Calls fail at the provider

The router has tried: `x-llmvega-attempts` counts the calls it made, and `x-llmvega-fallbacks`
names the groups it fell back to. [The error reference](reference/errors.md) says which codes are
retried and which fall back.

```sh
llmvega deployments health list        # each deployment's state, and why it is cooling down
llmvega deployments health check       # test every deployment now
llmvega errors list                    # failures by day, code and deployment
```

- **`authentication_failed` or `permission_denied` from a provider** is the deployment's own key:
  expired, revoked, or without access to that model. A credential saved from the dashboard is
  changed on the Credentials page, and every model that uses it follows.
- **`no_deployments_available`** means every deployment of the group is cooling down after
  failures, or none matches the request's tags. `Retry-After` says when the first one comes back.
- **`timeout`** is the deployment's `timeout_ms`, `routing.stream_timeout_ms` for a stream gone
  quiet, or `routing.total_timeout_ms` for the whole request.
- **`api_connection_error`** is the network between the gateway and the provider: the deployment's
  `api_base`, DNS, a proxy, or TLS.

To see the request the gateway would send each deployment of a model, built from a chat request
but not sent, with credentials hidden:

```sh
llmvega debug transform --request '{"model": "claude", "messages": [{"role": "user", "content": "hi"}]}'
```

## An answer is not what the provider gives

The gateway translates between the API a caller uses and the provider's. A parameter with no
equivalent at the provider is refused with `unsupported_params`; one that only changes the output's
details is translated as closely as it can be. With `server.debug_headers: true`, responses carry
`x-llmvega-transform-warnings`, listing what was dropped or changed on the way.

## The dashboard

- **Links in emails point at the wrong address.** Set `server.public_url` to where people open the
  dashboard.
- **A page or a button is missing.** What each person sees follows their roles; an administrator
  can change them.

## Reporting a problem

Include the version (`llmvega --version`), the call id, the error's code and status, and the
gateway's log from around that time. Take out keys and prompts first. Report security problems
privately, as [SECURITY.md](../SECURITY.md) says.
