# Tracing in Langfuse

LLMVega can send every request it handles to [Langfuse](https://langfuse.com), with no change to the
applications calling it. Each request becomes a Langfuse trace holding one generation, with its
token usage, cost, latency, end user, session and tags.

This works with Langfuse Cloud and with a Langfuse you run yourself.

## Before you start

- A gateway with a database. Requests are exported once they are on the record, so
  `exports.destinations` needs `database` set; `llmvega check` says so if it is missing.
- A Langfuse project, and a public and secret key made in its settings.

## Setting it up

1. Give the gateway the Langfuse keys as environment variables:

   ```bash
   export LANGFUSE_PUBLIC_KEY="pk-lf-..."
   export LANGFUSE_SECRET_KEY="sk-lf-..."
   export LANGFUSE_HOST="https://cloud.langfuse.com"
   ```

   `LANGFUSE_HOST` is your project's region, such as `https://us.cloud.langfuse.com`, or your own
   Langfuse's address.

2. Add Langfuse as an export destination in `llmvega.yaml`:

   ```yaml
   exports:
     destinations:
       - name: langfuse
         kind: langfuse
         langfuse:
           host: "${env:LANGFUSE_HOST}"
           public_key: "${env:LANGFUSE_PUBLIC_KEY}"
           secret_key: "${env:LANGFUSE_SECRET_KEY}"
   ```

3. Check the configuration, then restart the gateway:

   ```bash
   llmvega check --config llmvega.yaml
   ```

4. Send a request. The optional headers name the end user, the session and tags, which Langfuse
   shows as the trace's user, session and tags:

   ```bash
   curl http://localhost:4000/v1/chat/completions \
     -H "Authorization: Bearer $LLMVEGA_API_KEY" \
     -H "Content-Type: application/json" \
     -H "x-llmvega-end-user-id: user-7" \
     -H "x-llmvega-session-id: chat-42" \
     -H "x-llmvega-tags: docs-demo" \
     -d '{"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "Hello"}]}'
   ```

5. Open the project in Langfuse. Requests arrive within a few seconds.

## What Langfuse receives

| In Langfuse | From the request |
|---|---|
| Trace name | The model asked for, such as `gpt-4o-mini` |
| User, session, tags | `x-llmvega-end-user-id`, `x-llmvega-session-id`, `x-llmvega-tags` (or the body's `user` and `metadata`) |
| Generation model | The model the provider actually ran |
| Usage | Input, output and total tokens, with cached and reasoning tokens when there are any |
| Cost | What the gateway charged the request |
| Level | `ERROR` when the request failed, with the error as its status message |
| Metadata | Request id, provider, deployment, attempts, fallbacks, cache hit, and the key, user, team and project ids |

Requests are sent in batches and retried if Langfuse is unreachable. Each trace's id is the request's
id, so a batch sent twice does not create duplicates.

## Prompts and completions

Only usage and metadata go by default. To send what was asked and answered as the trace's input and
output, keep bodies and include them in the destination:

```yaml
usage:
  store_bodies: true

exports:
  destinations:
    - name: langfuse
      kind: langfuse
      include_bodies: true
      langfuse:
        host: "${env:LANGFUSE_HOST}"
        public_key: "${env:LANGFUSE_PUBLIC_KEY}"
        secret_key: "${env:LANGFUSE_SECRET_KEY}"
```

`store_bodies` keeps conversations in the gateway's database too; see
[DATA_HANDLING.md](../DATA_HANDLING.md) before turning it on. Set `redact_identities: true` on the
destination to leave out key, user and end-user identifiers.

## Per team

Teams and organizations can have their own Langfuse destination, added through the management API,
so each team's requests go to its own Langfuse project. Their addresses must start with one of
`exports.allowed_destinations`. See [`exports`](reference/configuration.md#exports) for every setting.
