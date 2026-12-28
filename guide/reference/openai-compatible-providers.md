# OpenAI-compatible providers

<!-- Written by `LV_UPDATE_REFERENCE=1 cargo test -p lv-providers --test reference` from the code; do not edit. -->

These 59 providers serve OpenAI's API, so one adapter serves them all. Each is an entry in
`config/providers.toml`, built into the gateway. Any other server with OpenAI's API works as
`provider: openai` with its `api_base`. A deployment names a provider by its id:

```yaml
model_groups:
  - name: llama
    deployments:
      - {provider: groq, model: llama-3.3-70b-versatile, api_key: "${env:GROQ_API_KEY}"}
```

Without `api_key`, the key is read from the variable in the *Key* column. A provider with no
address needs `api_base` on every deployment; one whose address holds `${NAME}` takes `NAME` from
`credentials` (in lower case) or the environment. None of these has been checked against its
real API yet: each is tested against the shared OpenAI tests and its request addresses.

| Id | Provider | Address | Key | Embeddings | Rerank |
|---|---|---|---|---|---|
| `ai21` | AI21 (Jamba) | `https://api.ai21.com/studio/v1` | `AI21_API_KEY` | no | no |
| `aiml` | AI/ML API | `https://api.aimlapi.com/v1` | `AIML_API_KEY` | yes | no |
| `azure_ai` | Azure AI Foundry (model inference API; api_base = https://<resource>.services.ai.azure.com/models) | `api_base` on the deployment | `AZURE_AI_API_KEY` | yes | yes, cohere's shape |
| `baseten` | Baseten (Model APIs; dedicated deployments via api_base) | `https://inference.baseten.co/v1` | `BASETEN_API_KEY` | no | no |
| `bytez` | Bytez | `https://api.bytez.com/models/v2/openai/v1` | `BYTEZ_API_KEY` | no | no |
| `cerebras` | Cerebras | `https://api.cerebras.ai/v1` | `CEREBRAS_API_KEY` | no | no |
| `clarifai` | Clarifai | `https://api.clarifai.com/v2/ext/openai/v1` | `CLARIFAI_PAT` | no | no |
| `cloudflare` | Cloudflare Workers AI | `https://api.cloudflare.com/client/v4/accounts/${CLOUDFLARE_ACCOUNT_ID}/ai/v1` | `CLOUDFLARE_API_KEY` | yes | no |
| `cometapi` | CometAPI | `https://api.cometapi.com/v1` | `COMETAPI_KEY` | yes | no |
| `custom_llm` | A provider of your own: a service answering OpenAI's chat, embeddings and images API, such as llmvega.custom.serve in the Python SDK; api_base = its address, api_key = its shared secret if it has one | `api_base` on the deployment | none needed | yes | no |
| `dashscope` | Alibaba Cloud Model Studio (DashScope, Qwen; international endpoint) | `https://dashscope-intl.aliyuncs.com/compatible-mode/v1` | `DASHSCOPE_API_KEY` | yes | no |
| `datarobot` | DataRobot LLM gateway (api_base for self-managed or other regions) | `https://app.datarobot.com/api/v2/genai/llmgw` | `DATAROBOT_API_TOKEN` | no | no |
| `deepinfra` | DeepInfra | `https://api.deepinfra.com/v1/openai` | `DEEPINFRA_API_KEY` | yes | no |
| `deepseek` | DeepSeek | `https://api.deepseek.com/v1` | `DEEPSEEK_API_KEY` | no | no |
| `docker_model_runner` | Docker Model Runner | `http://localhost:12434/engines/v1` | none needed | yes | no |
| `empower` | Empower | `https://app.empower.dev/api/v1` | `EMPOWER_API_KEY` | no | no |
| `featherless_ai` | Featherless AI | `https://api.featherless.ai/v1` | `FEATHERLESS_AI_API_KEY` | no | no |
| `fireworks_ai` | Fireworks AI | `https://api.fireworks.ai/inference/v1` | `FIREWORKS_API_KEY` | yes | yes, cohere's shape |
| `friendliai` | FriendliAI (serverless; dedicated endpoints via api_base) | `https://api.friendli.ai/serverless/v1` | `FRIENDLI_TOKEN` | no | no |
| `galadriel` | Galadriel | `https://api.galadriel.com/v1` | `GALADRIEL_API_KEY` | no | no |
| `github` | GitHub Models | `https://models.github.ai/inference` | `GITHUB_TOKEN` | yes | no |
| `gradient_ai` | DigitalOcean Gradient AI (serverless inference) | `https://inference.do-ai.run/v1` | `GRADIENT_AI_API_KEY` | no | no |
| `groq` | Groq | `https://api.groq.com/openai/v1` | `GROQ_API_KEY` | no | no |
| `heroku` | Heroku Managed Inference | `https://us.inference.heroku.com/v1` | `HEROKU_API_KEY` | no | no |
| `hosted_vllm` | vLLM (self-hosted) | `api_base` on the deployment | none needed | yes | no |
| `huggingface` | Hugging Face Inference Providers (router; TGI/TEI endpoints via api_base) | `https://router.huggingface.co/v1` | `HF_TOKEN` | yes | no |
| `hyperbolic` | Hyperbolic | `https://api.hyperbolic.xyz/v1` | `HYPERBOLIC_API_KEY` | no | no |
| `infinity` | Infinity (self-hosted embeddings and rerank; api_base = the server's address) | `api_base` on the deployment | none needed | yes | yes, cohere's shape |
| `jina_ai` | Jina AI (embeddings and rerank) | `https://api.jina.ai/v1` | `JINA_AI_API_KEY` | yes | yes, cohere's shape |
| `lambda_ai` | Lambda | `https://api.lambda.ai/v1` | `LAMBDA_API_KEY` | no | no |
| `lemonade` | Lemonade Server | `http://localhost:8000/api/v1` | none needed | yes | no |
| `llamafile` | llamafile | `http://localhost:8080/v1` | none needed | yes | no |
| `lm_studio` | LM Studio | `http://localhost:1234/v1` | none needed | yes | no |
| `maritalk` | Maritaca AI (Sabiá) | `https://chat.maritaca.ai/api` | `MARITALK_API_KEY` | no | no |
| `minimax` | MiniMax | `https://api.minimax.io/v1` | `MINIMAX_API_KEY` | no | no |
| `mistral` | Mistral AI | `https://api.mistral.ai/v1` | `MISTRAL_API_KEY` | yes | no |
| `modelscope` | ModelScope API-Inference | `https://api-inference.modelscope.cn/v1` | `MODELSCOPE_API_KEY` | no | no |
| `moonshot` | Moonshot AI (Kimi) | `https://api.moonshot.ai/v1` | `MOONSHOT_API_KEY` | no | no |
| `nebius` | Nebius AI Studio | `https://api.studio.nebius.com/v1` | `NEBIUS_API_KEY` | yes | no |
| `novita` | Novita AI | `https://api.novita.ai/v3/openai` | `NOVITA_API_KEY` | yes | no |
| `nscale` | Nscale | `https://inference.api.nscale.com/v1` | `NSCALE_API_KEY` | no | no |
| `nvidia_nim` | NVIDIA NIM | `https://integrate.api.nvidia.com/v1` | `NVIDIA_NIM_API_KEY` | yes | no |
| `ollama_openai` | Ollama (OpenAI-compatible endpoint; the native API is provider `ollama`) | `http://localhost:11434/v1` | none needed | yes | no |
| `openrouter` | OpenRouter | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` | no | no |
| `ovhcloud` | OVHcloud AI Endpoints | `https://oai.endpoints.kepler.ai.cloud.ovh.net/v1` | `OVHCLOUD_API_KEY` | yes | no |
| `perplexity` | Perplexity | `https://api.perplexity.ai` | `PERPLEXITYAI_API_KEY` | no | no |
| `predibase` | Predibase (api_base = https://serving.app.predibase.com/<tenant>/deployments/v2/llms/<deployment>/v1) | `api_base` on the deployment | `PREDIBASE_API_KEY` | no | no |
| `recraft` | Recraft (images: /v1/images/generations) | `https://external.api.recraft.ai/v1` | `RECRAFT_API_KEY` | no | no |
| `sambanova` | SambaNova | `https://api.sambanova.ai/v1` | `SAMBANOVA_API_KEY` | no | no |
| `scaleway` | Scaleway Generative APIs | `https://api.scaleway.ai/v1` | `SCW_SECRET_KEY` | yes | no |
| `together_ai` | Together AI | `https://api.together.xyz/v1` | `TOGETHER_API_KEY` | yes | yes, cohere's shape |
| `triton` | NVIDIA Triton (OpenAI-compatible frontend; api_base = the server's address) | `api_base` on the deployment | none needed | yes | no |
| `vercel_ai_gateway` | Vercel AI Gateway | `https://ai-gateway.vercel.sh/v1` | `VERCEL_AI_GATEWAY_API_KEY` | yes | no |
| `volcengine` | Volcengine Ark | `https://ark.cn-beijing.volces.com/api/v3` | `VOLCENGINE_API_KEY` | yes | no |
| `voyage` | Voyage AI (embeddings and rerank) | `https://api.voyageai.com/v1` | `VOYAGE_API_KEY` | yes | yes, voyage's shape |
| `wandb` | W&B Inference | `https://api.inference.wandb.ai/v1` | `WANDB_API_KEY` | no | no |
| `xai` | xAI | `https://api.x.ai/v1` | `XAI_API_KEY` | no | no |
| `xinference` | Xinference | `http://127.0.0.1:9997/v1` | none needed | yes | yes, cohere's shape |
| `zai` | Z.ai (GLM) | `https://api.z.ai/api/paas/v4` | `ZAI_API_KEY` | no | no |
