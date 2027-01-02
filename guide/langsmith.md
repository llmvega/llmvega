# Tracing in LangSmith

LLMVega can send every request it handles to [LangSmith](https://smith.langchain.com), with no change
to the applications calling it. Each request becomes a root `llm` run in the project you choose,
with its token usage, cost, latency, tags, end user and session.

## Before you start

- A gateway with a database. Requests are exported once they are on the record, so
  `exports.destinations` needs `database` set; `llmvega check` says so if it is missing.
- A LangSmith API key, made in LangSmith's settings.

## Setting it up

1. Give the gateway the key as an environment variable:

   ```bash
   export LANGSMITH_API_KEY="lsv2_..."
   ```

2. Add LangSmith as an export destination in `llmvega.yaml`:

   ```yaml
   exports:
     destinations:
       - name: langsmith
         kind: langsmith
         langsmith:
           api_key: "${env:LANGSMITH_API_KEY}"
           project: "llm-gateway"
   ```

   Runs go to the `project` named here, which is `default` if it is left out. For LangSmith's EU
   region, add `endpoint: "https://eu.api.smith.langchain.com"`; for a self-hosted LangSmith, its
   API's address.

3. Check the configuration, then restart the gateway:

   ```bash
   llmvega check --config llmvega.yaml
   ```

4. Send a request. The optional headers name the end user, the session and tags:

   ```bash
   curl http://localhost:4000/v1/chat/completions \
     -H "Authorization: Bearer $LLMVEGA_API_KEY" \
     -H "Content-Type: application/json" \
     -H "x-llmvega-end-user-id: user-7" \
     -H "x-llmvega-session-id: chat-42" \
     -H "x-llmvega-tags: docs-demo" \
     -d '{"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "Hello"}]}'
   ```

5. Open the project in LangSmith. Runs arrive within a few seconds.

## What LangSmith receives

| In LangSmith | From the request |
|---|---|
| Run name | The model asked for, such as `gpt-4o-mini` |
| Run type | `llm`, as a root run of its own trace |
| Tags | `x-llmvega-tags` (or the body's `metadata.tags`) |
| Token usage | Input, output and total tokens |
| Cost | What the gateway charged the request |
| Error | The error, when the request failed |
| Metadata | `ls_provider` and `ls_model_name`, `end_user`, `session_id`, and the request id, deployment, attempts, fallbacks, cache hit, cost breakdown and the key, user, team and project ids |

Requests are sent in batches and retried if LangSmith is unreachable. Each run's id is the request's
id, so a batch sent twice does not create duplicates.

## Prompts and completions

Only usage and metadata go by default, so runs have empty inputs. To send what was asked and
answered as the run's inputs and outputs, keep bodies and include them in the destination:

```yaml
usage:
  store_bodies: true

exports:
  destinations:
    - name: langsmith
      kind: langsmith
      include_bodies: true
      langsmith:
        api_key: "${env:LANGSMITH_API_KEY}"
        project: "llm-gateway"
```

`store_bodies` keeps conversations in the gateway's database too; see
[DATA_HANDLING.md](../DATA_HANDLING.md) before turning it on. Set `redact_identities: true` on the
destination to leave out key, user and end-user identifiers.

## Per team

Teams and organizations can have their own LangSmith destination, added through the management API,
so each team's requests go to its own project. Their addresses must start with one of
`exports.allowed_destinations`. See [`exports`](reference/configuration.md#exports) for every setting.
