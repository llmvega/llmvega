# Providers

A deployment names its provider by id, the provider's model by `model`, and how to sign in by
`api_key` or `credentials`:

```yaml
model_groups:
  - name: claude
    deployments:
      - provider: anthropic
        model: claude-haiku-4-5
        api_key: ${env:ANTHROPIC_API_KEY}
```

Without `api_key`, each provider reads its key from the environment variable named below, so a
deployment can be as short as `{provider: anthropic, model: claude-haiku-4-5}`. Every value can be
`${env:…}` or `${secret:…}` ([configuration reference](reference/configuration.md)).

This page covers the providers with adapters of their own. The [OpenAI-compatible
providers](reference/openai-compatible-providers.md) (Groq, Mistral, Together AI, vLLM and about
sixty more) share OpenAI's adapter and are listed on a page of their own. Any other server with
OpenAI's API works as `provider: openai` with its `api_base`, and a provider you write yourself,
such as one served by the Python SDK's `llmvega.custom`, as `provider: custom_llm`.

## Which providers have been checked against their real APIs

Every adapter is tested against recorded and mocked responses. Only **OpenAI** and **Anthropic**
have also been run against their real APIs (chat, streaming with real usage, tool calls, and the
gateway end to end with the official SDKs). The others are yet to be; the
[verification log](../docs/provider-verification.md) records each run and how to make one.

## Model providers

| Id | Provider | Key, or how it signs in | Serves |
|---|---|---|---|
| `openai` | OpenAI | `OPENAI_API_KEY` | everything in OpenAI's API |
| `anthropic` | Anthropic | `ANTHROPIC_API_KEY` | chat, the Messages API passed through as it is, token counting, batches |
| `azure` | Azure OpenAI | `AZURE_API_KEY`, or Entra ID ([below](#azure-openai)) | OpenAI's API on your Azure deployments |
| `gemini` | Google Gemini API | `GEMINI_API_KEY` (or `GOOGLE_API_KEY`) | chat, embeddings, Imagen images, speech |
| `vertex_ai` | Google Vertex AI | Google credentials ([below](#vertex-ai)) | Gemini and Claude models, embeddings, rerank, Imagen, batches |
| `bedrock` | Amazon Bedrock | AWS credentials or a Bedrock API key ([below](#amazon-bedrock-sagemaker-and-polly)) | chat (Converse), embeddings, rerank, images, batches |
| `sagemaker` | Amazon SageMaker | AWS credentials, as Bedrock's | chat and embeddings on your endpoints |
| `cohere` | Cohere | `COHERE_API_KEY` | chat, embeddings, rerank |
| `ollama` | Ollama | none; `http://localhost:11434` unless `api_base` says otherwise | chat, embeddings |
| `replicate` | Replicate | `REPLICATE_API_KEY` (or `REPLICATE_API_TOKEN`) | chat, through predictions |
| `databricks` | Databricks Model Serving | a token or a service principal ([below](#databricks)) | OpenAI's API on serving endpoints |
| `snowflake` | Snowflake Cortex | a token or a key pair ([below](#snowflake-cortex)) | chat, embeddings |
| `sap` | SAP generative AI hub | an AI Core service key ([below](#sap-generative-ai-hub)) | chat on AI Core deployments |
| `watsonx` | IBM watsonx.ai | an IBM Cloud API key ([below](#ibm-watsonxai)) | chat, embeddings |
| `oci` | OCI Generative AI | an OCI signing key ([below](#oci-generative-ai)) | chat, embeddings |

## Image, speech and transcription providers

These answer OpenAI's image and audio endpoints (`/v1/images/generations`, `/v1/audio/speech`,
`/v1/audio/transcriptions`), so OpenAI's SDKs call them unchanged.

| Id | Provider | Key | Serves |
|---|---|---|---|
| `stability` | Stability AI | `STABILITY_API_KEY` | images |
| `black_forest_labs` | Black Forest Labs (FLUX) | `BFL_API_KEY` | images |
| `fal_ai` | fal.ai | `FAL_KEY` | images |
| `runwayml` | Runway | `RUNWAYML_API_SECRET` | images |
| `deepgram` | Deepgram | `DEEPGRAM_API_KEY` | transcription, speech |
| `elevenlabs` | ElevenLabs | `ELEVENLABS_API_KEY` | speech, transcription |
| `assemblyai` | AssemblyAI | `ASSEMBLYAI_API_KEY` | transcription |
| `soniox` | Soniox | `SONIOX_API_KEY` | transcription |
| `aws_polly` | Amazon Polly | AWS credentials, as Bedrock's | speech; the model is Polly's engine (`neural`, `generative`, …) |

## Signing in to the clouds

A setting under `credentials` is read first; the environment variable in brackets is the fallback.

### Azure OpenAI

`api_base` is your resource's address (`https://<resource>.openai.azure.com`), `model` the name of
your Azure deployment, and `api_version` the API version, if not the built-in default. Set
`base_model` to the OpenAI model it runs, so that it is priced right.

```yaml
- provider: azure
  model: gpt4o-prod
  base_model: gpt-4o
  api_base: https://my-resource.openai.azure.com
  api_key: ${env:AZURE_API_KEY}
```

Without a key, it signs in with Entra ID: a service principal's `azure_tenant_id`,
`azure_client_id` and `azure_client_secret` (`AZURE_TENANT_ID`, `AZURE_CLIENT_ID`,
`AZURE_CLIENT_SECRET`; `azure_authority_host` for a sovereign cloud), or a token you obtain
yourself in `credentials.access_token` or `AZURE_AD_TOKEN`.

### Vertex AI

`model` is the publisher's model name (`gemini-2.5-flash`, or `claude-…` for Anthropic's models on
Vertex), `region` the location (`VERTEX_LOCATION`, default `us-central1`; `global` for the global
endpoint), and `credentials.vertex_project` the project (`VERTEX_PROJECT` or
`GOOGLE_CLOUD_PROJECT`; else the credentials' own project).

It signs in with, in order: a token in `credentials.access_token`; a service-account or
authorized-user JSON in `credentials.vertex_credentials`, inline or as a file path
(`GOOGLE_APPLICATION_CREDENTIALS`); or, on Google Cloud, the metadata server's workload identity.

```yaml
- provider: vertex_ai
  model: gemini-2.5-flash
  region: europe-west4
  credentials:
    vertex_project: my-project
    vertex_credentials: /etc/llmvega/vertex-sa.json
```

### Amazon Bedrock, SageMaker and Polly

`region` is the AWS region (`AWS_REGION` or `AWS_DEFAULT_REGION`). For Bedrock, `model` is the
Bedrock model or inference profile id; for SageMaker, the endpoint's name, with
`credentials.sagemaker_inference_component` for an inference component on a shared endpoint.

A Bedrock API key in `api_key` (or `AWS_BEARER_TOKEN_BEDROCK`) needs nothing else. Otherwise the
requests are signed with AWS credentials, found in this order:

1. `credentials.aws_access_key_id`, `aws_secret_access_key` and `aws_session_token`
   (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`);
2. a profile of the shared credentials file (`credentials.aws_profile_name` or `AWS_PROFILE`;
   `aws_shared_credentials_file` or `AWS_SHARED_CREDENTIALS_FILE`);
3. web identity, as on EKS (`AWS_ROLE_ARN` and `AWS_WEB_IDENTITY_TOKEN_FILE`);
4. the container's or the instance's role (ECS, EC2).

`credentials.aws_role_name` assumes that role, using the credentials of 1, 2 or 4
(`aws_session_name` names the session); with `aws_web_identity_token_file` as well, it assumes the
role through web identity instead.

```yaml
- provider: bedrock
  model: anthropic.claude-3-5-haiku-20241022-v1:0
  region: us-east-1
  credentials:
    aws_role_name: arn:aws:iam::123456789012:role/llmvega-bedrock
```

### Databricks

`model` is the serving endpoint's name, and `api_base` the workspace's address (`DATABRICKS_HOST`).
It signs in with a personal access token in `api_key` (`DATABRICKS_TOKEN`), or as a service
principal through OAuth with `databricks_client_id` and `databricks_client_secret`
(`DATABRICKS_CLIENT_ID`, `DATABRICKS_CLIENT_SECRET`).

### Snowflake Cortex

`credentials.snowflake_account` is the account (`SNOWFLAKE_ACCOUNT`). It signs in with a
programmatic access token in `api_key` (`SNOWFLAKE_PAT`), or with a key pair:
`snowflake_private_key`, a PEM inline or a file path (`SNOWFLAKE_PRIVATE_KEY` or
`SNOWFLAKE_PRIVATE_KEY_PATH`), and `snowflake_user` (`SNOWFLAKE_USER`).

### SAP generative AI hub

`model` is the AI Core deployment id. It signs in with the AI Core service key, its JSON in
`credentials.sap_service_key` (`AICORE_SERVICE_KEY`), or its parts in `sap_client_id`,
`sap_client_secret` and `sap_auth_url` (`AICORE_CLIENT_ID`, `AICORE_CLIENT_SECRET`,
`AICORE_AUTH_URL`), with the AI API's address in `sap_api_url` (`AICORE_BASE_URL`) when the key
does not hold it. `sap_resource_group` (`AICORE_RESOURCE_GROUP`) defaults to `default`.

### IBM watsonx.ai

`api_base` is the region's address, such as `https://us-south.ml.cloud.ibm.com` (`WATSONX_URL`),
and `credentials.watsonx_project_id` or `watsonx_space_id` the project or space
(`WATSONX_PROJECT_ID`, `WATSONX_SPACE_ID`). It exchanges an IBM Cloud API key in `api_key`
(`WATSONX_APIKEY` or `WATSONX_API_KEY`) for a token, or uses a token you give it in
`credentials.access_token` (`WATSONX_TOKEN`).

### OCI Generative AI

`region` is the OCI region, such as `us-chicago-1` (`OCI_REGION`). Requests are signed with an API
signing key: `oci_private_key`, a PEM inline or a file path (`OCI_PRIVATE_KEY` or
`OCI_PRIVATE_KEY_PATH`), with `oci_tenancy`, `oci_user` and `oci_fingerprint` (`OCI_TENANCY`,
`OCI_USER`, `OCI_FINGERPRINT`). `oci_compartment_id` (`OCI_COMPARTMENT_ID`) defaults to the
tenancy.

## Batches

OpenAI-format batches (`/v1/batches`) run on `openai`, `azure`, `anthropic`, `bedrock` and
`vertex_ai` deployments; others refuse them with `unsupported_params`.
