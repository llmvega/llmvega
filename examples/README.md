# Examples

Each example runs as it is against a LLMVega gateway. `make examples` runs all of them against a gateway in front of the mock provider, with the guardrail and plugin below in the path, and checks what each one prints.

| Example | What it shows |
|---|---|
| [quickstart/](quickstart/) | LLMVega and PostgreSQL with real OpenAI and Anthropic models, in Docker Compose |
| [openai_sdk.py](openai_sdk.py) | The official OpenAI SDK: a reply, a streamed reply, the cost of a call, embeddings |
| [anthropic_sdk.py](anthropic_sdk.py) | The official Anthropic SDK, answered by any model group |
| [gemini_sdk.py](gemini_sdk.py) | Google's Gen AI SDK, answered by any model group |
| [llmvega_sdk.py](llmvega_sdk.py) | LLMVega's own Python SDK, with what the gateway did with each call |
| [rag.py](rag.py) | Retrieval-augmented generation: files in a vector store, searched, and given to the model |
| [guardrail_webhook.py](guardrail_webhook.py) | A guardrail service: refuses attempts to override instructions, masks email addresses |
| [plugin_webhook.py](plugin_webhook.py) | A plugin: replaces internal code names in prompts, refuses prompts that are too long |
| [migrate/](migrate/) | Converting another gateway's configuration with `llmvega import` |
| [key_bridge.py](key_bridge.py) | An `auth` plugin that keeps another gateway's keys working while applications move ([guide](../guide/migrating.md#2-keys)) |

## Running them

Every Python example reads `LLMVEGA_BASE_URL` (default `http://localhost:4000`), `LLMVEGA_API_KEY`, and `LLMVEGA_MODEL` for the model group to use. With [uv](https://docs.astral.sh/uv/), each runs with its one dependency:

```sh
export LLMVEGA_API_KEY=sk-...   # a virtual key, or the master key
LLMVEGA_MODEL=gpt uv run --with openai examples/openai_sdk.py
LLMVEGA_MODEL=claude uv run --with anthropic examples/anthropic_sdk.py
LLMVEGA_MODEL=gpt uv run --with google-genai examples/gemini_sdk.py
```

The guardrail and the plugin use only the standard library. Each one's file says how to point the gateway at it.

## Quickstart

With Docker, an OpenAI key and an Anthropic key:

```sh
cd examples/quickstart
cp .env.example .env     # fill in the keys and passwords
docker compose up --build
```

Then, from another terminal:

```sh
set -a; . examples/quickstart/.env; set +a
curl -s localhost:4000/v1/chat/completions -H "authorization: Bearer $LV_MASTER_KEY" \
  -H 'content-type: application/json' \
  -d '{"model": "gpt", "messages": [{"role": "user", "content": "Hello"}]}'

# A virtual key for an application to use instead of the master key, limited to two models:
curl -s localhost:4000/admin/v1/keys -H "authorization: Bearer $LV_MASTER_KEY" \
  -H 'content-type: application/json' -d '{"name": "my-app", "models": ["gpt", "claude"]}'
```

For production, use `deploy/compose/docker-compose.prod.yml`, the Helm chart or the Terraform modules in `deploy/`, and read [operations/](../operations/README.md).
