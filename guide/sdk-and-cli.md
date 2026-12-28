# The SDK and the command line

Three ways to work with a gateway besides its HTTP APIs: the SDKs applications already use, LLMVega's
own Python SDK, and the `llmvega` command line for managing it.

## The SDKs you have

Applications keep their SDK and change its address and key. Model names are model group names.

| SDK | Address | Key |
|---|---|---|
| OpenAI's, any language | `http://localhost:4000/v1` | `api_key` |
| Anthropic's | `http://localhost:4000` | `api_key`, sent as `x-api-key` |
| Google's Gen AI | `http://localhost:4000`, with `api_version="v1beta"` | `api_key` |

Each answers with any model group, whichever provider serves it: Claude through OpenAI's SDK, GPT
through Anthropic's. Errors arrive as the SDK's own exceptions ([errors](reference/errors.md)).
[examples/](../examples/README.md) has one script for each.

Options for the gateway go in as extra body fields or headers:

- `tags` (or the `x-llmvega-tags` header) label the request in reports and, with `routing.enable_tag_filtering`, choose deployments by tag;
  `x-llmvega-priority` and `x-llmvega-timeout` set its priority and time limit.
- `user` (or `metadata.user_id`) names the end user, for their budgets and limits.
- `fallbacks` in the body adds fallback groups for one request.
- `x-llmvega-no-log` keeps what was said out of the request log, where `usage.allow_no_log` lets it.

The answer's headers say what the gateway did: `x-llmvega-call-id`, `x-llmvega-model-group`,
`x-llmvega-deployment-id`, `x-llmvega-attempts`, `x-llmvega-fallbacks` and
`x-llmvega-response-cost`.

## LLMVega's Python SDK

`llmvega`, in [sdk/python](../sdk/python/README.md), covers the same model APIs with typed answers
that carry those headers, and the management API:

```python
import llmvega

client = llmvega.Client()   # LLMVEGA_BASE_URL and LLMVEGA_API_KEY
reply = client.chat.completions.create(model="gpt", messages=[{"role": "user", "content": "Hello"}], tags=["docs"])
print(reply.text, reply.response_meta.model_group, reply.response_meta.cost)

key = client.admin.keys.create(name="ci", models=["gpt"], expires_in="30d")
```

It retries rate limits, timeouts and unavailable providers as `Retry-After` asks, raises each failure
as its kind (`RateLimitError`, `BudgetExceededError` and the rest) with the call id, and has an async
client. It also carries the gateway's router and provider adapters, compiled in, for applications
that call providers directly with no gateway in between. Build it from the repository:

```sh
cd sdk/python && maturin build --release -o dist && pip install dist/llmvega-*.whl
```

## The command line

`llmvega` is also the management command line. Every operation of the management API is a
command, named from its path:

```sh
llmvega commands                         # all of them
llmvega keys create --help               # one, with its options
llmvega keys create --name ci --models gpt,claude --expires-in 30d
llmvega keys list --all                  # every page, as one list
llmvega usage query --from 2026-12-01 --to 2026-12-31
llmvega instances drain <instance id>
```

Options fill the request's fields: strings as given, lists separated by commas, anything else as
JSON. `--data '{…}'` or `--data @body.json` gives the whole body, with options beside it replacing its
fields. Answers are printed as JSON, for `jq`.

To sign in:

```sh
llmvega login                 # opens the dashboard in a browser to approve it
llmvega login --no-browser    # prints the page to open, for a remote shell
llmvega logout
```

`llmvega login` keeps a key in `~/.config/llmvega/credentials.json`, readable only by you, which
lasts `auth.cli_login.key_lifetime_secs` (a day) and acts as you.
Commands use, in turn, `--gateway-url` and `--gateway-key`, then `LLMVEGA_URL` and
`LLMVEGA_API_KEY`, then the signed-in key. In scripts and pipelines, use a key made for them in
`LLMVEGA_API_KEY` rather than signing in.

The other commands run on the gateway's machine with its configuration: `serve`, `check`, `migrate`,
`setup`, `import`, `rotate-secrets`, `purge-audit`, `openapi`, `config-schema` and `health`.
`llmvega <command> --help` describes each.
