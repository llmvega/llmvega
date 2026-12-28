use std::{collections::BTreeMap, sync::Arc};

use serde::Deserialize;

use crate::{
    ProviderAdapter,
    anthropic::AnthropicAdapter,
    bedrock::BedrockAdapter,
    cohere::CohereAdapter,
    databricks::DatabricksAdapter,
    gemini::GeminiAdapter,
    oci::OciAdapter,
    ollama::OllamaAdapter,
    openai::{OpenAiAdapter, OpenAiQuirks, RerankStyle},
    sagemaker::SageMakerAdapter,
    sap::SapAdapter,
    snowflake::SnowflakeAdapter,
    watsonx::WatsonxAdapter,
};

const BUILTIN_COMPAT: &str = include_str!("../../../config/providers.toml");

/// One `[providers.<id>]` entry of `providers.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompatProviderSpec {
    pub display_name: Option<String>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    #[serde(default = "yes")]
    pub auth_required: bool,
    #[serde(default)]
    pub max_completion_tokens: bool,
    #[serde(default)]
    pub top_k: bool,
    #[serde(default = "yes")]
    pub embeddings: bool,
    /// `authorization` (default, `Bearer <key>`) or a raw header name such as `api-key`.
    #[serde(default)]
    pub auth_header: Option<String>,
    /// Static query string appended to every request URL.
    #[serde(default)]
    pub query: Option<String>,
    /// The rerank endpoint's shape: `cohere` or `voyage`. None: no rerank.
    #[serde(default)]
    pub rerank: Option<String>,
    /// The rerank endpoint's path under the base (default `rerank`).
    #[serde(default)]
    pub rerank_path: Option<String>,
    /// The embedding request field that carries `dimensions` (default `dimensions`).
    #[serde(default)]
    pub dimensions_field: Option<String>,
    /// Whether embedding requests may carry `user` (default true).
    #[serde(default = "yes")]
    pub embedding_user: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct CompatFile {
    providers: BTreeMap<String, CompatProviderSpec>,
}

/// The OpenAI-compatible providers built in, as `config/providers.toml` defines them.
pub fn builtin_compat_specs() -> BTreeMap<String, CompatProviderSpec> {
    toml::from_str::<CompatFile>(BUILTIN_COMPAT).map(|f| f.providers).unwrap_or_default()
}

/// The ids of the providers with adapters of their own, rather than entries in `providers.toml`.
pub fn native_ids() -> Vec<String> {
    let compat = builtin_compat_specs();
    ProviderRegistry::builtin().ids().filter(|id| !compat.contains_key(*id)).map(str::to_string).collect()
}

/// Lookup table from provider id to adapter.
#[derive(Clone, Default)]
pub struct ProviderRegistry {
    adapters: BTreeMap<String, Arc<dyn ProviderAdapter>>,
}

impl ProviderRegistry {
    /// Native adapters plus every OpenAI-compatible provider in the built-in `providers.toml`.
    pub fn builtin() -> Self {
        let mut r = Self::default();
        r.register(Arc::new(OpenAiAdapter::openai()));
        r.register(Arc::new(AnthropicAdapter));
        r.register(Arc::new(OpenAiAdapter::azure()));
        r.register(Arc::new(BedrockAdapter::default()));
        r.register(Arc::new(SageMakerAdapter::default()));
        r.register(Arc::new(DatabricksAdapter::default()));
        r.register(Arc::new(SnowflakeAdapter::default()));
        r.register(Arc::new(SapAdapter::default()));
        r.register(Arc::new(WatsonxAdapter::default()));
        r.register(Arc::new(OciAdapter));
        r.register(Arc::new(GeminiAdapter));
        r.register(Arc::new(CohereAdapter));
        r.register(Arc::new(OllamaAdapter));
        r.register(Arc::new(crate::vertex::VertexAdapter::default()));
        r.register(Arc::new(crate::replicate::ReplicateAdapter));
        r.register(Arc::new(crate::deepgram::DeepgramAdapter));
        r.register(Arc::new(crate::elevenlabs::ElevenLabsAdapter));
        r.register(Arc::new(crate::assemblyai::AssemblyAiAdapter));
        r.register(Arc::new(crate::soniox::SonioxAdapter));
        r.register(Arc::new(crate::polly::PollyAdapter::default()));
        r.register(Arc::new(crate::stability::StabilityAdapter));
        r.register(Arc::new(crate::bfl::BflAdapter));
        r.register(Arc::new(crate::fal::FalAdapter));
        r.register(Arc::new(crate::runway::RunwayAdapter));
        r.load_compat_toml(BUILTIN_COMPAT).expect("built-in providers.toml is valid");
        r
    }

    pub fn register(&mut self, adapter: Arc<dyn ProviderAdapter>) {
        self.adapters.insert(adapter.id().to_string(), adapter);
    }

    /// Registers OpenAI-compatible providers from a `providers.toml` document. Entries replace
    /// existing providers with the same id, so operators can override built-ins.
    pub fn load_compat_toml(&mut self, toml_src: &str) -> Result<(), String> {
        let file: CompatFile = toml::from_str(toml_src).map_err(|e| format!("invalid providers.toml: {e}"))?;
        for (id, spec) in file.providers {
            let rerank = match spec.rerank.as_deref() {
                None => None,
                Some(style) => Some(RerankStyle::parse(style).ok_or_else(|| {
                    format!("invalid providers.toml: provider `{id}` has rerank `{style}` (expected cohere or voyage)")
                })?),
            };
            let quirks = OpenAiQuirks {
                use_max_completion_tokens: spec.max_completion_tokens,
                supports_top_k: spec.top_k,
                supports_embeddings: spec.embeddings,
                auth_required: spec.auth_required,
                auth_header: spec.auth_header.unwrap_or_else(|| "authorization".into()),
                query: spec.query,
                rerank,
                rerank_path: spec.rerank_path.unwrap_or_else(|| "rerank".into()),
                dimensions_field: spec.dimensions_field.unwrap_or_else(|| "dimensions".into()),
                embedding_user: spec.embedding_user,
            };
            self.register(Arc::new(OpenAiAdapter::new(id, spec.base_url, spec.api_key_env, quirks)));
        }
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn ProviderAdapter>> {
        self.adapters.get(id).cloned()
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.adapters.keys().map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_registry_contains_native_and_compat_providers() {
        let r = ProviderRegistry::builtin();
        for id in [
            "openai",
            "anthropic",
            "azure",
            "bedrock",
            "gemini",
            "cohere",
            "ollama",
            "ollama_openai",
            "vertex_ai",
            "huggingface",
            "azure_ai",
            "cloudflare",
            "groq",
            "deepseek",
            "hosted_vllm",
            "together_ai",
            "deepgram",
            "elevenlabs",
            "assemblyai",
            "soniox",
            "aws_polly",
            "stability",
            "black_forest_labs",
            "fal_ai",
            "runwayml",
            "recraft",
            "voyage",
            "jina_ai",
            "infinity",
        ] {
            assert!(r.get(id).is_some(), "missing {id}");
        }
        assert!(r.get("nope").is_none());
    }

    #[test]
    fn stage_12_compat_providers_build_requests_at_their_documented_addresses() {
        use lv_types::{TransformReport, wire::openai_chat::decode_request};
        let r = ProviderRegistry::builtin();
        let conv =
            decode_request(serde_json::json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]})).unwrap();
        let chat = |id: &str, t: crate::Target| {
            r.get(id).unwrap_or_else(|| panic!("missing {id}")).build_chat(&conv, &t, &mut TransformReport::default())
        };
        let keyed = |p: &str| crate::Target {
            provider: p.into(),
            model: "m".into(),
            api_key: Some(crate::Secret::new("k")),
            ..Default::default()
        };
        for (id, url) in [
            ("hyperbolic", "https://api.hyperbolic.xyz/v1/chat/completions"),
            ("lambda_ai", "https://api.lambda.ai/v1/chat/completions"),
            ("nebius", "https://api.studio.nebius.com/v1/chat/completions"),
            ("novita", "https://api.novita.ai/v3/openai/chat/completions"),
            ("nscale", "https://inference.api.nscale.com/v1/chat/completions"),
            ("featherless_ai", "https://api.featherless.ai/v1/chat/completions"),
            ("friendliai", "https://api.friendli.ai/serverless/v1/chat/completions"),
            ("github", "https://models.github.ai/inference/chat/completions"),
            ("moonshot", "https://api.moonshot.ai/v1/chat/completions"),
            ("minimax", "https://api.minimax.io/v1/chat/completions"),
            ("zai", "https://api.z.ai/api/paas/v4/chat/completions"),
            ("dashscope", "https://dashscope-intl.aliyuncs.com/compatible-mode/v1/chat/completions"),
            ("volcengine", "https://ark.cn-beijing.volces.com/api/v3/chat/completions"),
            ("baseten", "https://inference.baseten.co/v1/chat/completions"),
            ("clarifai", "https://api.clarifai.com/v2/ext/openai/v1/chat/completions"),
            ("galadriel", "https://api.galadriel.com/v1/chat/completions"),
            ("heroku", "https://us.inference.heroku.com/v1/chat/completions"),
            ("scaleway", "https://api.scaleway.ai/v1/chat/completions"),
            ("ovhcloud", "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1/chat/completions"),
            ("wandb", "https://api.inference.wandb.ai/v1/chat/completions"),
            ("vercel_ai_gateway", "https://ai-gateway.vercel.sh/v1/chat/completions"),
            ("gradient_ai", "https://inference.do-ai.run/v1/chat/completions"),
            ("datarobot", "https://app.datarobot.com/api/v2/genai/llmgw/chat/completions"),
            ("modelscope", "https://api-inference.modelscope.cn/v1/chat/completions"),
            ("ai21", "https://api.ai21.com/studio/v1/chat/completions"),
            ("maritalk", "https://chat.maritaca.ai/api/chat/completions"),
            ("bytez", "https://api.bytez.com/models/v2/openai/v1/chat/completions"),
            ("empower", "https://app.empower.dev/api/v1/chat/completions"),
            ("cometapi", "https://api.cometapi.com/v1/chat/completions"),
            ("aiml", "https://api.aimlapi.com/v1/chat/completions"),
        ] {
            let req = chat(id, keyed(id)).unwrap();
            assert_eq!(req.url, url, "{id}");
            assert!(req.headers.contains(&("authorization".into(), "Bearer k".into())), "{id}");
            // Without a key, it says which setting to use (GitHub's runners set GITHUB_TOKEN).
            if id != "github" || std::env::var("GITHUB_TOKEN").is_err() {
                let e = chat(id, crate::Target { api_key: None, ..keyed(id) }).unwrap_err();
                assert_eq!(e.kind, lv_types::ErrorKind::Authentication, "{id}");
            }
        }
        // Local servers need no key.
        for (id, url) in [
            ("llamafile", "http://localhost:8080/v1/chat/completions"),
            ("xinference", "http://127.0.0.1:9997/v1/chat/completions"),
            ("docker_model_runner", "http://localhost:12434/engines/v1/chat/completions"),
            ("lemonade", "http://localhost:8000/api/v1/chat/completions"),
        ] {
            let req = chat(id, crate::Target { api_key: None, ..keyed(id) }).unwrap();
            assert_eq!(req.url, url, "{id}");
            assert!(!req.headers.iter().any(|(k, _)| k == "authorization"), "{id}");
        }
        // Per-deployment addresses must be given.
        for id in ["predibase", "triton", "custom_llm"] {
            assert!(chat(id, keyed(id)).unwrap_err().message.contains("api_base"), "{id}");
            let t = crate::Target { api_base: Some("http://h/v1".into()), ..keyed(id) };
            assert_eq!(chat(id, t).unwrap().url, "http://h/v1/chat/completions");
        }
        // A provider of one's own takes a key when it has one, and needs none.
        let own = |key: Option<&str>| crate::Target {
            api_base: Some("http://h/v1".into()),
            api_key: key.map(crate::Secret::new),
            ..keyed("custom_llm")
        };
        assert!(
            chat("custom_llm", own(Some("s"))).unwrap().headers.contains(&("authorization".into(), "Bearer s".into()))
        );
        assert!(!chat("custom_llm", own(None)).unwrap().headers.iter().any(|(k, _)| k == "authorization"));
    }

    #[test]
    fn rejects_unknown_fields() {
        let mut r = ProviderRegistry::default();
        assert!(r.load_compat_toml("[providers.x]\nbase_urll = \"http://x\"\n").is_err());
        r.load_compat_toml("[providers.x]\nbase_url = \"http://x\"\n").unwrap();
        assert!(r.get("x").is_some());
    }

    #[test]
    fn compat_rerank_and_embedding_options() {
        use lv_types::{EmbeddingRequest, RerankRequest};
        let mut r = ProviderRegistry::default();
        assert!(r.load_compat_toml("[providers.x]\nrerank = \"other\"\n").is_err());
        let r = ProviderRegistry::builtin();
        let t = |p: &str| crate::Target {
            provider: p.into(),
            model: "m".into(),
            api_key: Some(crate::Secret::new("k")),
            api_base: Some("http://h/v1".into()),
            ..Default::default()
        };
        let rr = RerankRequest { query: "q".into(), documents: vec!["a".into()], top_n: Some(1), ..Default::default() };
        let voyage = r.get("voyage").unwrap().build_rerank(&rr, &t("voyage")).unwrap();
        assert_eq!(voyage.url, "http://h/v1/rerank");
        assert_eq!((voyage.body["top_k"].clone(), voyage.body.get("top_n")), (serde_json::json!(1), None));
        let jina = r.get("jina_ai").unwrap().build_rerank(&rr, &t("jina_ai")).unwrap();
        assert_eq!(
            (jina.body["top_n"].clone(), jina.body["return_documents"].clone()),
            (serde_json::json!(1), serde_json::json!(false))
        );
        assert!(r.get("groq").unwrap().build_rerank(&rr, &t("groq")).is_err());
        let er = EmbeddingRequest::from_openai(
            serde_json::json!({"model": "m", "input": "x", "dimensions": 256, "user": "u"}),
        )
        .unwrap();
        let v = r.get("voyage").unwrap().build_embedding(&er, &t("voyage")).unwrap();
        assert_eq!(
            (v.body["output_dimension"].clone(), v.body.get("dimensions"), v.body.get("user")),
            (serde_json::json!(256), None, None)
        );
        let out = r
            .get("voyage")
            .unwrap()
            .parse_rerank(
                &serde_json::json!({"data": [{"index": 0, "relevance_score": 0.1}, {"index": 1, "relevance_score": 0.7}], "usage": {"total_tokens": 9}}),
                &rr,
            )
            .unwrap();
        assert_eq!((out.results.len(), out.results[0].index, out.input_tokens), (1, 1, Some(9)));
    }
}
