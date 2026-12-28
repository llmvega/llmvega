# Error reference

<!-- Written by `LV_UPDATE_REFERENCE=1 cargo test -p lv-types --test error_reference` from the code; do not edit. -->

Every error LLMVega returns has a stable `code`, whichever API the request came in on. The
body takes the shape of that API, so each SDK raises its usual exception, and the HTTP status
is the same for all three. Every response carries `x-llmvega-call-id`, which finds the request
in the request log (`llmvega requests get <call id>`). Rate limits, and groups whose deployments are
all cooling down, also send `Retry-After` in seconds.

## Error bodies

The OpenAI-compatible endpoints (`/v1/chat/completions`, `/v1/responses`, `/v1/embeddings` and the
rest):

```json
{
  "error": {
    "code": "rate_limited",
    "message": "rate limit reached for key `my-app`: 60 requests a minute",
    "param": null,
    "provider": "llmvega",
    "type": "rate_limit_error"
  }
}
```

The Anthropic Messages API (`/v1/messages`), which has no `code`; the status and `type` tell them apart.
A stream that fails after it has started sends the same body as an `error` event, preceded by a
`: error-code <code>` comment line, which SDKs ignore:

```json
{
  "error": {
    "message": "rate limit reached for key `my-app`: 60 requests a minute",
    "type": "rate_limit_error"
  },
  "type": "error"
}
```

The Gemini API (`/v1beta/models/…`), whose `code` is the HTTP status; the stable code is the
`reason` of the `ErrorInfo` entry in `details` (upper case, domain `llmvega`):

```json
{
  "error": {
    "code": 429,
    "details": [
      {
        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
        "domain": "llmvega",
        "reason": "RATE_LIMITED"
      }
    ],
    "message": "rate limit reached for key `my-app`: 60 requests a minute",
    "status": "RESOURCE_EXHAUSTED"
  }
}
```

The management API (`/admin/v1`) answers errors as problem details instead
(`application/problem+json`, with `type`, `title`, `status`, `code` and `detail`), and its codes
are its own: `invalid_request`, `not_found`, `permission_denied`, `conflict`,
`precondition_failed` and the like. The codes below are those of the model APIs.

## Codes

*Retried* and *Fallbacks* say what the router does when a deployment fails with the error:
whether it tries again (the same deployment after a backoff, or another deployment of the
group), and which `routing` fallback list it then turns to. An error the gateway raises before
routing, such as an unknown key, is returned at once.

| Code | HTTP | OpenAI `type` | Anthropic `type` | Gemini `status` | Retried | Fallbacks |
|---|---|---|---|---|---|---|
| [`bad_request`](#bad_request) | 400 | `invalid_request_error` | `invalid_request_error` | `INVALID_ARGUMENT` | no | none |
| [`unsupported_params`](#unsupported_params) | 400 | `invalid_request_error` | `invalid_request_error` | `INVALID_ARGUMENT` | no | none |
| [`authentication_failed`](#authentication_failed) | 401 | `authentication_error` | `authentication_error` | `UNAUTHENTICATED` | on another deployment | `fallbacks` |
| [`permission_denied`](#permission_denied) | 403 | `permission_error` | `permission_error` | `PERMISSION_DENIED` | on another deployment | `fallbacks` |
| [`not_found`](#not_found) | 404 | `invalid_request_error` | `not_found_error` | `NOT_FOUND` | on another deployment | `fallbacks` |
| [`context_window_exceeded`](#context_window_exceeded) | 400 | `invalid_request_error` | `invalid_request_error` | `INVALID_ARGUMENT` | no | `context_window_fallbacks` |
| [`content_policy_violation`](#content_policy_violation) | 400 | `invalid_request_error` | `invalid_request_error` | `INVALID_ARGUMENT` | no | `content_policy_fallbacks` |
| [`unprocessable_entity`](#unprocessable_entity) | 422 | `invalid_request_error` | `invalid_request_error` | `INVALID_ARGUMENT` | no | none |
| [`rate_limited`](#rate_limited) | 429 | `rate_limit_error` | `rate_limit_error` | `RESOURCE_EXHAUSTED` | yes | `fallbacks` |
| [`budget_exceeded`](#budget_exceeded) | 429 | `rate_limit_error` | `rate_limit_error` | `RESOURCE_EXHAUSTED` | no | none, unless deployments are out of budget |
| [`budget_exceeded`](#budget_exceeded) | 402 | `rate_limit_error` | `rate_limit_error` | `RESOURCE_EXHAUSTED` | no | none |
| [`timeout`](#timeout) | 408 | `timeout_error` | `api_error` | `DEADLINE_EXCEEDED` | yes | `fallbacks` |
| [`api_connection_error`](#api_connection_error) | 502 | `api_connection_error` | `api_error` | `INTERNAL` | yes | `fallbacks` |
| [`service_unavailable`](#service_unavailable) | 503 | `service_unavailable_error` | `overloaded_error` | `UNAVAILABLE` | yes | `fallbacks` |
| [`internal_server_error`](#internal_server_error) | 500 | `server_error` | `api_error` | `INTERNAL` | yes | `fallbacks` |
| [`no_deployments_available`](#no_deployments_available) | 503 | `service_unavailable_error` | `overloaded_error` | `UNAVAILABLE` | no | `fallbacks` |

### `bad_request`

The request is malformed or names a parameter or value the gateway or the provider refuses. The message says which; `param` names the field when it is known. Fix the request; retrying it unchanged fails the same way.

### `unsupported_params`

The deployment's provider cannot do what the request asks: an endpoint it does not serve (batches, a native Anthropic or OpenAI path) or an option it has no equivalent for. Use a model group whose provider supports it. Parameters that only change the output's details are translated per provider rather than refused.

### `authentication_failed`

The key in `Authorization` (or `x-api-key`, `x-goog-api-key`) is missing, unknown, expired or revoked. From a provider, the deployment's own key was refused: the deployment is cooled down and another one is tried.

### `permission_denied`

The key is valid but may not do this: the model is not in its allow-list, the end user or the client's address is blocked, or a role lacks the permission. An administrator can widen the key, team or role.

### `not_found`

No such model group, file, batch, response or other object, or one that belongs to another team. Model names are the `model_groups` names (or aliases), not provider model names.

### `context_window_exceeded`

The prompt does not fit the model's context window. Deployments whose `max_input_tokens` is too small are skipped before calling them. Shorten the prompt, or set `routing.context_window_fallbacks` to a group with a larger window.

### `content_policy_violation`

A guardrail blocked the request or the reply, or the provider refused it for its content. The message names the guardrail and why. `routing.content_policy_fallbacks` can send the request to another group when a provider refuses it.

### `unprocessable_entity`

The request is well formed but cannot be processed, for instance when a plugin refuses it. The message says why.

### `rate_limited`

A rate limit was reached: requests or tokens a minute, or tokens a day, set on the key, its user, team or another scope, or the provider's own limit. `Retry-After` says when to try again. A provider's limit is retried and other deployments are tried first.

### `budget_exceeded`

A budget is used up: the key's, user's, team's, project's, organization's, customer's or a tag's. Another model would not help, so there is no fallback. When every deployment of a group is out of its own budget, the fallbacks are tried. Raise the budget or wait for it to reset.

With HTTP 402: The same as `budget_exceeded`, answered with 402 because `budgets.exceeded_status` is 402.

### `timeout`

The provider did not answer in time: the deployment's `timeout_ms` (or `routing.timeout_ms`), `stream_timeout_ms` for a stream gone quiet, or `routing.total_timeout_ms` for the whole request. Retried, then other deployments and fallbacks are tried.

### `api_connection_error`

The gateway could not reach the provider: DNS, TLS or a refused or dropped connection. Retried on other deployments. If it persists, check the deployment's `api_base` and the network path to the provider.

### `service_unavailable`

The provider is overloaded or down (502, 503, 529): retried, then other deployments and fallbacks are tried. From the gateway itself: it is at capacity, or the database or Redis it needs to check keys and budgets cannot be reached; `/readyz` and its logs say which.

### `internal_server_error`

The provider failed (500), or the gateway did. Retried. If the gateway's own logs show an error with the response's `x-llmvega-call-id`, please report it.

### `no_deployments_available`

No deployment of the group can take the request: they are cooling down after failures, or none matches the request's tags, or a routing plugin chose none of them. When they are cooling down, `Retry-After` says when the first cooldown ends. The cooldown and health metrics show which deployments and why.

## Errors from providers

A provider's error is classified by its status and message: 400 or 413 with a message about the
context length becomes `context_window_exceeded`, 400 with one about content policy becomes
`content_policy_violation`, 408 and 504 become `timeout`, 502, 503 and 529 become
`service_unavailable`, and the rest map to the code for their status. The provider's message is
passed on in `message`, and `provider` names the provider.
