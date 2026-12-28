//! Live tests against real provider APIs. Each provider runs only when its model variable is set;
//! otherwise it is skipped. Variables (see `scripts/live.env.example`):
//!
//! - `LV_LIVE_<PROVIDER>_MODEL` (required to run), `LV_LIVE_<PROVIDER>_API_KEY`
//! - optional `LV_LIVE_<PROVIDER>_API_BASE`, `_API_VERSION`, `_REGION`
//! - Vertex AI: `LV_LIVE_VERTEX_AI_CREDENTIALS` (service-account JSON path), `LV_LIVE_VERTEX_AI_PROJECT`
//! - Bedrock: standard `AWS_*` variables, or `LV_LIVE_BEDROCK_API_KEY` for a Bedrock API key
//!
//! Run: `make live` (or `cargo test -p lv-providers --test live -- --nocapture --test-threads=1`).
//! Record passing runs in docs/provider-verification.md.

use futures::StreamExt;
use lv_providers::{ProviderRegistry, Secret, Target, exec};
use lv_types::{Block, OutputDelta, wire::openai_chat::decode_request};
use serde_json::json;

fn var(provider: &str, suffix: &str) -> Option<String> {
    std::env::var(format!("LV_LIVE_{}_{suffix}", provider.to_uppercase())).ok().filter(|v| !v.is_empty())
}

fn live_target(provider: &str) -> Option<Target> {
    let model = var(provider, "MODEL")?;
    let mut t = Target {
        provider: provider.into(),
        model,
        api_key: var(provider, "API_KEY").map(Secret::new),
        api_base: var(provider, "API_BASE"),
        api_version: var(provider, "API_VERSION"),
        region: var(provider, "REGION"),
        ..Default::default()
    };
    if let Some(c) = var(provider, "CREDENTIALS") {
        t.credentials.insert("vertex_credentials".into(), Secret::new(c));
    }
    if let Some(p) = var(provider, "PROJECT") {
        t.credentials.insert("vertex_project".into(), Secret::new(p));
    }
    Some(t)
}

/// Providers whose models generally cannot call tools through this API.
const NO_TOOLS: &[&str] = &["replicate"];

async fn check_provider(provider: &str) {
    let Some(target) = live_target(provider) else {
        eprintln!("skip  {provider}: LV_LIVE_{}_MODEL not set", provider.to_uppercase());
        return;
    };
    let reg = ProviderRegistry::builtin();
    let adapter = reg.get(provider).expect("provider registered");
    let client = lv_http::build_client().unwrap();

    // Generous limits: reasoning models spend output tokens before they answer.
    let conv = decode_request(json!({
        "model": "live", "max_tokens": 1024,
        "messages": [{"role": "user", "content": "Reply with exactly the word: pong"}]
    }))
    .unwrap();
    let res =
        exec::chat(&client, adapter.as_ref(), &conv, &target).await.unwrap_or_else(|e| panic!("{provider} chat: {e}"));
    let usage = res.output.usage.expect("usage");
    assert!(res.output.text().to_lowercase().contains("pong"), "{provider}: unexpected reply {:?}", res.output.text());
    if provider != "replicate" {
        assert!(!usage.estimated, "{provider} must report real usage");
    }

    let mut sconv = conv.clone();
    sconv.stream = true;
    let s = exec::chat_stream(&client, adapter.clone(), &sconv, &target)
        .await
        .unwrap_or_else(|e| panic!("{provider} stream: {e}"));
    let deltas: Vec<OutputDelta> =
        s.stream.map(|d| d.unwrap_or_else(|e| panic!("{provider} stream: {e}"))).collect().await;
    let text: String = deltas
        .iter()
        .filter_map(|d| if let OutputDelta::Text { text, .. } = d { Some(text.as_str()) } else { None })
        .collect();
    assert!(text.to_lowercase().contains("pong"), "{provider}: streamed {text:?}");
    assert!(deltas.iter().any(|d| matches!(d, OutputDelta::Usage { .. })), "{provider}: streamed usage");

    if !NO_TOOLS.contains(&provider) {
        let tools = decode_request(json!({
            "model": "live", "max_tokens": 1024,
            "messages": [{"role": "user", "content": "What is the weather in Paris? Use the tool."}],
            "tools": [{"type": "function", "function": {"name": "get_weather", "description": "Current weather for a city", "parameters": {
                "type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}}}],
            "tool_choice": "required"
        }))
        .unwrap();
        let res = exec::chat(&client, adapter.as_ref(), &tools, &target)
            .await
            .unwrap_or_else(|e| panic!("{provider} tools: {e}"));
        assert!(
            res.output.choices[0]
                .blocks
                .iter()
                .any(|b| matches!(b, Block::ToolCall { name, .. } if name == "get_weather")),
            "{provider}: expected a tool call, got {:?}",
            res.output.choices[0].blocks
        );
    }
    eprintln!(
        "PASS  {provider} ({}): chat, streaming{}",
        target.model,
        if NO_TOOLS.contains(&provider) { "" } else { ", tool calling" }
    );
}

/// One test per provider, so a failing provider never hides the results of the others.
macro_rules! live {
    ($($name:ident => $provider:literal),* $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() {
                check_provider($provider).await;
            }
        )*
    };
}

live! {
    live_openai => "openai",
    live_anthropic => "anthropic",
    live_azure => "azure",
    live_bedrock => "bedrock",
    live_gemini => "gemini",
    live_vertex_ai => "vertex_ai",
    live_cohere => "cohere",
    live_ollama => "ollama",
    live_replicate => "replicate",
    live_groq => "groq",
    live_deepseek => "deepseek",
    live_xai => "xai",
    live_mistral => "mistral",
    live_together_ai => "together_ai",
    live_fireworks_ai => "fireworks_ai",
    live_openrouter => "openrouter",
    live_cerebras => "cerebras",
    live_deepinfra => "deepinfra",
    live_perplexity => "perplexity",
    live_huggingface => "huggingface",
    live_nvidia_nim => "nvidia_nim",
    live_sambanova => "sambanova",
}
