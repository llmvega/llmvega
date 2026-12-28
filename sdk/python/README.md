# llmvega (Python)

A Python client for the LLMVega gateway: the inference API with typed answers, and the
management API.

```python
import llmvega

client = llmvega.Client(base_url="http://localhost:4000", api_key="sk-...")  # or LLMVEGA_BASE_URL / LLMVEGA_API_KEY

reply = client.chat.completions.create(model="gpt", messages=[{"role": "user", "content": "Hello"}], tags=["docs"])
print(reply.text)
print(reply.response_meta.model_group, reply.response_meta.cost)

with client.chat.completions.create(model="gpt", messages=[...], stream=True) as stream:
    chunks = list(stream)
whole = llmvega.stream_chunk_builder(chunks)
```

`llmvega.AsyncClient` has the same methods, to be awaited; streams are read with `async for`.

## What it covers

- **Inference:** `chat.completions`, `completions`, `embeddings`, `images`, `audio`
  (speech, transcriptions, translations), `moderations`, `rerank`, `responses`, `messages`
  (Anthropic's API on any model), `models`, `files`, `batches`, `vector_stores` (and their
  files, with `create_and_poll`), `rag`, `search` (and `search.tools`), `ocr`, `videos`
  (with `create_and_poll` and `download_content`).
- **Management:** `client.admin.keys` (with `rotate`, `block`, `unblock`), `organizations`
  and `teams` (with members), `projects`, `users`, `budgets` (with `assign`), `usage.query`
  and `usage.spend`, `requests`, `prompts`, `mcp_servers`, `search_tools`,
  `object_permissions`. Any other resource is reached by its path:
  `client.admin.alert_rules.list()`, or `client.admin.request("GET", "status")`.
  - Lists come a page at a time (`next_cursor`), or all at once with `list_all()`.
  - `update(..., if_match=obj.response_meta.etag)` changes an object only if nothing else
    changed it first.
  - `create(..., idempotency_key=...)` is safe to retry.

## Without a gateway

The package has the gateway's router, provider adapters and prices built in (`llmvega._core`,
compiled from the Rust core), so an application can call providers straight from Python:

```python
router = llmvega.Router(
    model_list=[
        {"model_name": "gpt", "model": "openai/gpt-4o"},          # key from OPENAI_API_KEY
        {"model_name": "gpt", "provider": "azure", "model": "gpt4o-prod", "api_base": "https://...", "api_key": "..."},
        {"model_name": "claude", "model": "anthropic/claude-sonnet-4"},
    ],
    fallbacks={"gpt": ["claude"]},
    num_retries=2,
    routing_strategy="least-busy",
)
reply = router.chat.completions.create(model="gpt", messages=[...])
print(reply.response_meta.deployment_id, reply.response_meta.cost)

reply = llmvega.completion(model="openai/gpt-4o", messages=[...])   # one call, no setup
```

- `Router` and `AsyncRouter` offer `chat.completions` (with streaming), `embeddings`, `rerank`,
  `images.generate`, `audio.speech`, `moderations`, `responses` and `ocr`.
- The one-call functions: `completion`, `embedding`, `image_generation`, `speech`, `rerank`,
  `moderation`, `responses` and `ocr`, each with an `a`-prefixed async form.
- `config=` takes a whole gateway configuration, and `redis_url=` shares routing state with
  other processes.
- **Prices:** `get_model_info`, `cost_per_token`, `completion_cost`, `model_cost`,
  `register_model`, `get_max_tokens`, `token_counter` (an estimate), and the `supports_*`
  checks. They read the catalog the gateway uses.
- **Callbacks:** subclass `llmvega.CustomLogger` and pass `Router(callbacks=[...])`, or add to
  `llmvega.callbacks`, `llmvega.success_callback` and `llmvega.failure_callback`.
- **Budgets per user:** `llmvega.BudgetManager()`, given to a router, refuses a `user` whose
  budget is spent and adds each call's cost to their spend.
- **Providers of your own:** subclass `llmvega.CustomLLM` (chat, streaming, embeddings, images).
  Register it with `llmvega.custom_provider_map.append({"provider": "mine", "custom_handler": h})`
  and call `llmvega.completion(model="mine/any", ...)` in this process. For a router or the
  gateway, serve it with `llmvega.custom.serve(h, port=8100, api_key="...")` and give the
  deployment `provider: custom_llm` with `api_base: http://host:8100/v1`.

## Errors and retries

Failures are raised as their kind, all under `llmvega.LLMVegaError`:
- `ContextWindowExceededError`, `ContentPolicyViolationError`, `RateLimitError`,
  `BudgetExceededError`, `AuthenticationError`, `NotFoundError`, `PreconditionFailedError`,
  `APITimeoutError`, `APIConnectionError`, and the rest.
- Each one carries the gateway's `code`, the `provider` that failed, and the `call_id`,
  `model_group` and `deployment_id` the gateway reported.

Calls that fail for a reason worth retrying are tried again up to `max_retries` times (2 by
default), waiting as long as the gateway's `retry-after` asks. These are rate limits, timeouts
and unavailable providers. A spent budget is not retried. To use your own proxies, TLS settings
or connection pool, pass `http_client=httpx.Client(...)`.

## Routing hints

`tags=[...]`, `priority=` and `timeout=` on an inference call are sent to the gateway as its
routing headers. Parameters the SDK does not name go in as keywords, or in `extra_body`.

## Tests

`make sdk-test` builds the core with maturin and runs three sets of tests:
- the unit tests;
- the built-in router against the mock provider;
- the client against a real gateway and the mock provider.

To build a wheel: `cd sdk/python && maturin build --release`.
