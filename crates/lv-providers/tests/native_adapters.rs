//! Native adapters end-to-end against the mock provider: Azure OpenAI, Gemini, Bedrock
//! (SigV4 + event-stream), Cohere and Ollama (NDJSON).

use futures::StreamExt;
use lv_mock_provider::MockProvider;
use lv_providers::{ProviderRegistry, Secret, Target, exec};
use lv_types::{
    Block, EmbeddingRequest, ErrorKind, FinishReason, OutputDelta, RerankRequest, wire::openai_chat::decode_request,
};
use serde_json::{Value, json};

const KEY: &str = "mock-key";
const PROVIDERS: [&str; 5] = ["azure", "gemini", "bedrock", "cohere", "ollama"];

fn target(mock: &MockProvider, provider: &str, model: &str) -> Target {
    let base = format!("http://{}", mock.addr);
    let mut t = Target {
        provider: provider.into(),
        model: model.into(),
        api_base: Some(base),
        api_key: Some(Secret::new(KEY)),
        ..Default::default()
    };
    if provider == "bedrock" {
        // Exercise SigV4 rather than the bearer-token path.
        t.api_key = None;
        t.region = Some("us-east-1".into());
        t.credentials.insert("aws_access_key_id".into(), Secret::new("AKIDMOCK"));
        t.credentials.insert("aws_secret_access_key".into(), Secret::new("mock-secret"));
    }
    t
}

fn chat(stream: bool) -> Value {
    json!({"model": "x", "stream": stream, "messages": [{"role": "system", "content": "be brief"}, {"role": "user", "content": "hello native"}]})
}

fn text_of(deltas: &[OutputDelta]) -> String {
    deltas
        .iter()
        .filter_map(|d| if let OutputDelta::Text { text, .. } = d { Some(text.as_str()) } else { None })
        .collect()
}

#[tokio::test]
async fn chat_non_streaming() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let conv = decode_request(chat(false)).unwrap();
    for p in PROVIDERS {
        let res = exec::chat(&client, reg.get(p).unwrap().as_ref(), &conv, &target(&mock, p, "mock-model")).await;
        let res = res.unwrap_or_else(|e| panic!("{p}: {e}"));
        assert_eq!(res.output.text(), "Echo: hello native", "{p}");
        assert_eq!(res.output.choices[0].finish_reason, Some(FinishReason::Stop), "{p}");
        let u = res.output.usage.unwrap();
        assert!(!u.estimated && u.completion_tokens == 3, "{p}: {u:?}");
    }
    let paths: Vec<String> = mock.state.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(
        paths,
        vec![
            "/v1/chat/completions", // Azure forwards to the OpenAI handler after checking its own URL and api-key
            "/v1beta/models/mock-model:generateContent",
            "/model/mock-model/converse",
            "/v2/chat",
            "/api/chat",
        ]
    );
    let azure = &mock.state.requests()[0];
    assert_eq!(azure.headers.get("api-key").map(String::as_str), Some(KEY));
    let bedrock = &mock.state.requests()[2];
    assert!(bedrock.headers["authorization"].starts_with("AWS4-HMAC-SHA256 Credential=AKIDMOCK/"));
}

#[tokio::test]
async fn chat_streaming() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let conv = decode_request(chat(true)).unwrap();
    for p in PROVIDERS {
        let s = exec::chat_stream(&client, reg.get(p).unwrap(), &conv, &target(&mock, p, "mock-model"))
            .await
            .unwrap_or_else(|e| panic!("{p}: {e}"));
        let deltas: Vec<OutputDelta> = s.stream.map(|d| d.unwrap_or_else(|e| panic!("{p}: {e}"))).collect().await;
        assert_eq!(text_of(&deltas), "Echo: hello native", "{p}");
        assert!(deltas.contains(&OutputDelta::Finish { choice: 0, reason: FinishReason::Stop }), "{p}: {deltas:?}");
        let usages: Vec<_> = deltas
            .iter()
            .filter_map(|d| if let OutputDelta::Usage { usage } = d { Some(*usage) } else { None })
            .collect();
        assert_eq!(usages.len(), 1, "{p}");
        assert!(!usages[0].estimated, "{p}: real usage expected");
    }
}

#[tokio::test]
async fn tool_calls_streaming_and_not() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let body = |stream: bool| {
        json!({"model": "x", "stream": stream, "messages": [{"role": "user", "content": "weather?"}],
               "tools": [{"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object"}}}]})
    };
    for p in PROVIDERS.into_iter().filter(|p| *p != "cohere") {
        let a = reg.get(p).unwrap();
        let res =
            exec::chat(&client, a.as_ref(), &decode_request(body(false)).unwrap(), &target(&mock, p, "mock-tool"))
                .await
                .unwrap();
        let c = &res.output.choices[0];
        assert_eq!(c.finish_reason, Some(FinishReason::ToolCalls), "{p}");
        let Some(Block::ToolCall { name, arguments, .. }) =
            c.blocks.iter().find(|b| matches!(b, Block::ToolCall { .. }))
        else {
            panic!("{p}: no tool call")
        };
        assert_eq!(name, "get_weather");
        assert_eq!(serde_json::from_str::<Value>(arguments).unwrap(), json!({"location": "Paris"}), "{p}");

        let s =
            exec::chat_stream(&client, a.clone(), &decode_request(body(true)).unwrap(), &target(&mock, p, "mock-tool"))
                .await
                .unwrap();
        let deltas: Vec<OutputDelta> = s.stream.map(Result::unwrap).collect().await;
        assert!(
            deltas.iter().any(|d| matches!(d, OutputDelta::ToolCallStart { name, .. } if name == "get_weather")),
            "{p}"
        );
        let args: String = deltas
            .iter()
            .filter_map(|d| {
                if let OutputDelta::ToolCallArguments { fragment, .. } = d { Some(fragment.as_str()) } else { None }
            })
            .collect();
        assert_eq!(serde_json::from_str::<Value>(&args).unwrap(), json!({"location": "Paris"}), "{p}");
        assert!(deltas.contains(&OutputDelta::Finish { choice: 0, reason: FinishReason::ToolCalls }), "{p}");
    }
}

#[tokio::test]
async fn structured_output_on_bedrock_is_emulated_and_unwrapped() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let conv = decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "q"}],
        "response_format": {"type": "json_schema", "json_schema": {"name": "r", "schema": {"type": "object"}}}}))
    .unwrap();
    let res = exec::chat(&client, reg.get("bedrock").unwrap().as_ref(), &conv, &target(&mock, "bedrock", "mock-model"))
        .await
        .unwrap();
    assert_eq!(res.output.text(), r#"{"location":"Paris"}"#);
    assert_eq!(res.output.choices[0].finish_reason, Some(FinishReason::Stop));
    assert_eq!(res.report.emulated, vec!["json_schema_via_forced_tool"]);
}

#[tokio::test]
async fn errors_are_classified_per_provider() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let conv = decode_request(chat(false)).unwrap();
    for p in PROVIDERS {
        let a = reg.get(p).unwrap();
        for (model, want) in [
            ("mock-fail-429", ErrorKind::RateLimit),
            ("mock-fail-503", ErrorKind::ServiceUnavailable),
            ("mock-context", ErrorKind::ContextWindowExceeded),
        ] {
            let err = exec::chat(&client, a.as_ref(), &conv, &target(&mock, p, model)).await.unwrap_err();
            assert_eq!(err.kind, want, "{p} {model}: {err}");
            assert_eq!(err.provider.as_deref(), Some(p));
        }
        if p != "ollama" {
            let mut bad = target(&mock, p, "mock");
            bad.api_key = Some(Secret::new("wrong"));
            if p == "bedrock" {
                bad.credentials.clear();
            }
            let err = exec::chat(&client, a.as_ref(), &conv, &bad).await.unwrap_err();
            assert!(
                matches!(err.kind, ErrorKind::Authentication | ErrorKind::PermissionDenied | ErrorKind::BadRequest),
                "{p}: {err}"
            );
        }
    }
}

#[tokio::test]
async fn mid_stream_failures() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let conv = decode_request(
        json!({"model": "x", "stream": true, "messages": [{"role": "user", "content": "one two three four"}]}),
    )
    .unwrap();
    for (p, want) in [("bedrock", ErrorKind::RateLimit), ("gemini", ErrorKind::ServiceUnavailable)] {
        let s =
            exec::chat_stream(&client, reg.get(p).unwrap(), &conv, &target(&mock, p, "mock-midfail")).await.unwrap();
        let items: Vec<_> = s.stream.collect().await;
        assert!(items.iter().any(|i| matches!(i, Ok(OutputDelta::Text { .. }))), "{p}");
        assert_eq!(items.last().unwrap().as_ref().unwrap_err().kind, want, "{p}");
    }
}

#[tokio::test]
async fn embeddings_for_native_providers() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let req =
        EmbeddingRequest::from_openai(json!({"model": "e", "input": ["alpha", "beta"], "dimensions": 4})).unwrap();
    for p in ["azure", "gemini", "cohere", "ollama"] {
        let out = exec::embed(&client, reg.get(p).unwrap().as_ref(), &req, &target(&mock, p, "embed-model"))
            .await
            .unwrap_or_else(|e| panic!("{p}: {e}"));
        assert_eq!(out.data.len(), 2, "{p}");
        assert!(matches!(&out.data[0], lv_types::EmbeddingVector::Float(v) if v.len() == 4), "{p}");
    }
}

#[tokio::test]
async fn cohere_rerank() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let req = RerankRequest::from_json(json!({
        "model": "r", "query": "capital of france",
        "documents": ["Berlin is in Germany", "Paris is the capital of France", "France has wine"], "top_n": 2
    }))
    .unwrap();
    let out = exec::rerank(&client, reg.get("cohere").unwrap().as_ref(), &req, &target(&mock, "cohere", "rerank-v3.5"))
        .await
        .unwrap();
    assert_eq!(out.results.len(), 2);
    assert_eq!(out.results[0].index, 1);
    assert!(out.results[0].relevance_score > out.results[1].relevance_score);
    assert_eq!(out.search_units, Some(1));
    let err = exec::rerank(&client, reg.get("openai").unwrap().as_ref(), &req, &target(&mock, "openai", "x"))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::UnsupportedParams);
}

#[tokio::test]
async fn replicate_sync_polled_and_streamed_predictions() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let rep = reg.get("replicate").unwrap();
    let conv = |stream: bool| {
        decode_request(
            json!({"model": "x", "stream": stream, "messages": [{"role": "user", "content": "hello replicate"}]}),
        )
        .unwrap()
    };
    for model in ["meta/mock-llama", "meta/mock-poll", "owner/mock:abc123"] {
        let res = exec::chat(&client, rep.as_ref(), &conv(false), &target(&mock, "replicate", model))
            .await
            .unwrap_or_else(|e| panic!("{model}: {e}"));
        assert_eq!(res.output.text(), "Echo: hello replicate", "{model}");
        assert!(!res.output.usage.unwrap().estimated);
    }
    let s = exec::chat_stream(&client, rep.clone(), &conv(true), &target(&mock, "replicate", "meta/mock-llama"))
        .await
        .unwrap();
    let deltas: Vec<OutputDelta> = s.stream.map(Result::unwrap).collect().await;
    assert_eq!(text_of(&deltas), "Echo: hello replicate");
    assert!(deltas.contains(&OutputDelta::Finish { choice: 0, reason: FinishReason::Stop }));
    let err = exec::chat(&client, rep.as_ref(), &conv(false), &target(&mock, "replicate", "meta/mock-fail-422"))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::UnprocessableEntity);
    let paths: Vec<String> =
        mock.state.requests().into_iter().map(|r| r.body["model"].as_str().unwrap_or_default().to_string()).collect();
    assert!(paths.contains(&"version:abc123".to_string()), "versioned models use /v1/predictions");
}
