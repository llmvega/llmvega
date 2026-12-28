# Provider verification log

A provider counts as **live-verified** only after `crates/lv-providers/tests/live.rs` has passed against
its real API (chat, streaming with real usage, tool calling). Record each passing run below.

```sh
LV_LIVE_<PROVIDER>_API_KEY=... LV_LIVE_<PROVIDER>_MODEL=... make live
```

| Provider | Adapter | Mock/fixture tests | Live-verified (date, model) |
|---|---|---|---|
| openai | native (OpenAI family) | yes | **yes**, 2026-11-02, `gpt-4o-mini`: adapter (chat, streaming, tools) and gateway end to end (OpenAI + Anthropic SDKs, Responses API, fallback) |
| anthropic | native | yes | **yes**, 2026-11-02, `claude-haiku-4-5`: adapter (chat, streaming, tools) and gateway end to end (both SDKs, `/v1/messages` passthrough, native `count_tokens`, Responses bridge, fallback target) |
| azure | native (OpenAI family, deployment URLs, `api-key` or Entra ID) | yes, incl. Entra token flow | **not yet** |
| bedrock | native (Converse, SigV4 or API key, AWS event-stream) | yes; SigV4 checked against AWS's published example | **not yet** |
| gemini | native | yes | **not yet**: 2026-11-02 run authenticated, but `gemini-3.8-flash` returned 503 "high demand" on every attempt; retry later |
| vertex_ai | native (Gemini + Claude publishers, Google OAuth) | yes, incl. service-account token exchange | **not yet** |
| cohere | native (v2) | yes | **not yet** |
| replicate | native (predictions, polling, two-step streaming) | yes | **not yet** |
| ollama | native (`/api/chat`, NDJSON) | yes | **not yet** |
| groq, deepseek, xai, mistral, together_ai, fireworks_ai, openrouter, perplexity, cerebras, deepinfra, nvidia_nim, sambanova, hosted_vllm, lm_studio, ollama_openai, huggingface, azure_ai, cloudflare | OpenAI-compatible entry (`config/providers.toml`) | shared OpenAI-family tests | **not yet** |
| hyperbolic, lambda_ai, nebius, novita, nscale, featherless_ai, friendliai, github, moonshot, minimax, zai, dashscope, volcengine, baseten, clarifai, galadriel, predibase, triton, llamafile, xinference, docker_model_runner, lemonade, heroku, scaleway, ovhcloud, wandb, vercel_ai_gateway, gradient_ai, datarobot, modelscope, ai21, maritalk, bytez, empower, cometapi, aiml | OpenAI-compatible entry (`config/providers.toml`) | request addresses and sign-in checked; shared OpenAI-family tests | **not yet** |

Gateway-level live check: `make live-gateway` starts the real `llmvega` binary in front of every provider
configured in `$LV_DEV/live.env` (by default `.dev/live.env`) and drives it with the official OpenAI and Anthropic SDKs.

Latest gateway run, 2026-11-03, against real OpenAI and Anthropic: 21 passed, including stored Responses across providers,
stream replay, `/v1/responses/compact`, WebSocket mode, and a team's own key added through the management API. Gemini was
not included.
