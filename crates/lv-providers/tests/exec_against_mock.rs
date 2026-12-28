//! End-to-end adapter tests: real HTTP against the mock provider.

use std::time::Duration;

use futures::StreamExt;
use lv_mock_provider::MockProvider;
use lv_providers::{ProviderRegistry, Secret, Target, exec};
use lv_types::{
    Block, EmbeddingRequest, EmbeddingVector, ErrorKind, FinishReason, OutputDelta, wire::openai_chat::decode_request,
};
use serde_json::{Value, json};

const KEY: &str = "mock-key";

fn target(mock: &MockProvider, provider: &str, model: &str) -> Target {
    let api_base = if provider == "anthropic" { mock.anthropic_base() } else { mock.openai_base() };
    Target {
        provider: provider.into(),
        model: model.into(),
        api_base: Some(api_base),
        api_key: Some(Secret::new(KEY)),
        ..Default::default()
    }
}

fn chat_body(stream: bool) -> Value {
    json!({"model": "alias", "messages": [{"role": "user", "content": "hello there"}], "stream": stream})
}

async fn collect(stream: exec::DeltaStream) -> Vec<Result<OutputDelta, lv_types::LvError>> {
    stream.collect().await
}

#[tokio::test]
async fn openai_and_anthropic_non_streaming() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let conv = decode_request(chat_body(false)).unwrap();
    for provider in ["openai", "anthropic", "groq"] {
        let adapter = reg.get(provider).unwrap();
        let res = exec::chat(&client, adapter.as_ref(), &conv, &target(&mock, provider, "mock-model")).await.unwrap();
        assert_eq!(res.output.text(), "Echo: hello there", "{provider}");
        assert_eq!(res.output.choices[0].finish_reason, Some(FinishReason::Stop));
        let usage = res.output.usage.unwrap();
        assert!(!usage.estimated);
        assert_eq!(usage.completion_tokens, 3);
    }
    let paths: Vec<String> = mock.state.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(paths, vec!["/v1/chat/completions", "/v1/messages", "/v1/chat/completions"]);
}

#[tokio::test]
async fn streaming_text_for_both_formats() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let conv = decode_request(chat_body(true)).unwrap();
    for provider in ["openai", "anthropic"] {
        let s = exec::chat_stream(&client, reg.get(provider).unwrap(), &conv, &target(&mock, provider, "mock-model"))
            .await
            .unwrap();
        let deltas: Vec<OutputDelta> = collect(s.stream).await.into_iter().map(Result::unwrap).collect();
        let text: String = deltas
            .iter()
            .filter_map(|d| if let OutputDelta::Text { text, .. } = d { Some(text.as_str()) } else { None })
            .collect();
        assert_eq!(text, "Echo: hello there", "{provider}");
        assert!(matches!(deltas.first(), Some(OutputDelta::Start { .. })));
        assert!(deltas.contains(&OutputDelta::Finish { choice: 0, reason: FinishReason::Stop }));
        let usages: Vec<_> = deltas.iter().filter(|d| matches!(d, OutputDelta::Usage { .. })).collect();
        assert_eq!(usages.len(), 1, "{provider}: exactly one usage delta");
        let OutputDelta::Usage { usage } = usages[0] else { unreachable!() };
        assert!(!usage.estimated);
    }
    // Usage is requested upstream even though the client did not ask for it.
    let openai_req = &mock.state.requests()[0];
    assert_eq!(openai_req.body["stream_options"]["include_usage"], true);
}

#[tokio::test]
async fn streaming_tool_calls_for_both_formats() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let conv = decode_request(json!({
        "model": "alias", "stream": true,
        "messages": [{"role": "user", "content": "weather?"}],
        "tools": [{"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object"}}}]
    }))
    .unwrap();
    for provider in ["openai", "anthropic"] {
        let s = exec::chat_stream(&client, reg.get(provider).unwrap(), &conv, &target(&mock, provider, "mock-tool"))
            .await
            .unwrap();
        let deltas: Vec<OutputDelta> = collect(s.stream).await.into_iter().map(Result::unwrap).collect();
        assert!(
            deltas.iter().any(|d| matches!(d, OutputDelta::ToolCallStart { name, .. } if name == "get_weather")),
            "{provider}"
        );
        let args: String = deltas
            .iter()
            .filter_map(|d| {
                if let OutputDelta::ToolCallArguments { fragment, .. } = d { Some(fragment.as_str()) } else { None }
            })
            .collect();
        assert_eq!(args, r#"{"location":"Paris"}"#, "{provider}");
        assert!(deltas.contains(&OutputDelta::Finish { choice: 0, reason: FinishReason::ToolCalls }));
    }
}

#[tokio::test]
async fn non_streaming_tool_calls() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let conv = decode_request(json!({
        "model": "alias", "messages": [{"role": "user", "content": "weather?"}],
        "tools": [{"type": "function", "function": {"name": "lookup", "parameters": {"type": "object"}}}]
    }))
    .unwrap();
    for provider in ["openai", "anthropic"] {
        let res =
            exec::chat(&client, reg.get(provider).unwrap().as_ref(), &conv, &target(&mock, provider, "mock-tool"))
                .await
                .unwrap();
        let c = &res.output.choices[0];
        assert_eq!(c.finish_reason, Some(FinishReason::ToolCalls));
        assert!(
            matches!(&c.blocks[0], Block::ToolCall { name, arguments, .. } if name == "lookup" && arguments == r#"{"location":"Paris"}"#)
        );
    }
}

#[tokio::test]
async fn upstream_errors_are_classified() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let conv = decode_request(chat_body(false)).unwrap();
    let cases = [
        ("mock-fail-429", ErrorKind::RateLimit),
        ("mock-fail-503", ErrorKind::ServiceUnavailable),
        ("mock-fail-500", ErrorKind::InternalServer),
        ("mock-fail-404", ErrorKind::NotFound),
        ("mock-context", ErrorKind::ContextWindowExceeded),
    ];
    for provider in ["openai", "anthropic"] {
        let adapter = reg.get(provider).unwrap();
        for (model, want) in cases {
            let err = exec::chat(&client, adapter.as_ref(), &conv, &target(&mock, provider, model)).await.unwrap_err();
            assert_eq!(err.kind, want, "{provider} {model}: {err}");
            assert_eq!(err.provider.as_deref(), Some(provider));
            assert_eq!(err.model.as_deref(), Some(model));
        }
        let mut bad_key = target(&mock, provider, "mock");
        bad_key.api_key = Some(Secret::new("wrong"));
        let err = exec::chat(&client, adapter.as_ref(), &conv, &bad_key).await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::Authentication, "{provider}");
        // Streaming surfaces the same errors before any delta is produced.
        let sconv = decode_request(chat_body(true)).unwrap();
        let err = exec::chat_stream(&client, adapter.clone(), &sconv, &target(&mock, provider, "mock-fail-429"))
            .await
            .err()
            .unwrap();
        assert_eq!(err.kind, ErrorKind::RateLimit);
    }
    let err =
        exec::chat(&client, reg.get("openai").unwrap().as_ref(), &conv, &target(&mock, "openai", "mock-fail-429"))
            .await
            .unwrap_err();
    assert_eq!(err.retry_after, Some(Duration::ZERO));
}

#[tokio::test]
async fn timeouts_and_connection_failures() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let adapter = reg.get("openai").unwrap();
    let mut t = target(&mock, "openai", "mock-slow-500");
    t.timeout = Some(Duration::from_millis(100));
    t.stream_timeout = Some(Duration::from_millis(100));
    let err = exec::chat(&client, adapter.as_ref(), &decode_request(chat_body(false)).unwrap(), &t).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout);
    let err =
        exec::chat_stream(&client, adapter.clone(), &decode_request(chat_body(true)).unwrap(), &t).await.err().unwrap();
    assert_eq!(err.kind, ErrorKind::Timeout);

    let mut dead = target(&mock, "openai", "m");
    dead.api_base = Some("http://127.0.0.1:1/v1".into());
    let err =
        exec::chat(&client, adapter.as_ref(), &decode_request(chat_body(false)).unwrap(), &dead).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::ApiConnection);
}

#[tokio::test]
async fn mid_stream_errors_end_the_stream_with_an_error() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let conv = decode_request(
        json!({"model": "a", "stream": true, "messages": [{"role": "user", "content": "one two three four"}]}),
    )
    .unwrap();
    for (provider, want) in [("openai", ErrorKind::InternalServer), ("anthropic", ErrorKind::ServiceUnavailable)] {
        let s = exec::chat_stream(&client, reg.get(provider).unwrap(), &conv, &target(&mock, provider, "mock-midfail"))
            .await
            .unwrap();
        let items = collect(s.stream).await;
        assert!(items.iter().any(|i| matches!(i, Ok(OutputDelta::Text { .. }))), "{provider}");
        let last = items.last().unwrap();
        assert_eq!(last.as_ref().unwrap_err().kind, want, "{provider}");
    }
}

#[tokio::test]
async fn missing_usage_is_estimated_and_flagged() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    for provider in ["openai", "anthropic"] {
        let adapter = reg.get(provider).unwrap();
        let res = exec::chat(
            &client,
            adapter.as_ref(),
            &decode_request(chat_body(false)).unwrap(),
            &target(&mock, provider, "mock-nousage"),
        )
        .await
        .unwrap();
        assert!(res.output.usage.unwrap().estimated, "{provider}");
    }
    let s = exec::chat_stream(
        &client,
        reg.get("openai").unwrap(),
        &decode_request(chat_body(true)).unwrap(),
        &target(&mock, "openai", "mock-nousage"),
    )
    .await
    .unwrap();
    let items = collect(s.stream).await;
    let Some(Ok(OutputDelta::Usage { usage })) = items.last() else { panic!("last delta must be usage") };
    assert!(usage.estimated);
    assert!(usage.completion_tokens > 0);
}

#[tokio::test]
async fn embeddings() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let req = EmbeddingRequest::from_openai(json!({"model": "e", "input": ["alpha", "beta gamma"], "dimensions": 4}))
        .unwrap();
    let out = exec::embed(&client, reg.get("openai").unwrap().as_ref(), &req, &target(&mock, "openai", "embed-model"))
        .await
        .unwrap();
    assert_eq!(out.data.len(), 2);
    assert!(matches!(&out.data[0], EmbeddingVector::Float(v) if v.len() == 4));
    assert_eq!(out.usage.prompt_tokens, 3);
    let err = exec::embed(&client, reg.get("anthropic").unwrap().as_ref(), &req, &target(&mock, "anthropic", "x"))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::UnsupportedParams);
}

/// A provider whose streamed answers end in two parts, the way a busy server sends them: the last
/// event (`[DONE]`, or an error), then a moment later the end of the chunked body. Counts connections.
async fn split_ending_provider() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = connections.clone();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            counted.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    // One request: headers, then a body of content-length bytes.
                    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                        .unwrap_or(0);
                    while buf.len() < end + 4 + length {
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let body = String::from_utf8_lossy(&buf[end + 4..end + 4 + length]).to_string();
                    buf.drain(..end + 4 + length);
                    let last = if body.contains("broken") {
                        r#"data: {"error":{"message":"gone wrong","type":"server_error","code":500}}"#
                    } else {
                        "data: [DONE]"
                    };
                    let events = format!(
                        "data: {{\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"model\":\"m\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"hi\"}},\"finish_reason\":\"stop\"}}]}}\n\n{last}\n\n"
                    );
                    let start = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{events}\r\n",
                        events.len()
                    );
                    if sock.write_all(start.as_bytes()).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    if sock.write_all(b"0\r\n\r\n").await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (base, connections)
}

#[tokio::test]
async fn streamed_calls_leave_the_connection_to_be_used_again() {
    let (base, connections) = split_ending_provider().await;
    let client = lv_http::build_client().unwrap();
    let adapter = ProviderRegistry::builtin().get("openai").unwrap();
    let target = Target {
        provider: "openai".into(),
        model: "m".into(),
        api_base: Some(base),
        api_key: Some(Secret::new(KEY)),
        ..Default::default()
    };
    for (n, content) in ["first", "broken", "third"].into_iter().enumerate() {
        let conv =
            decode_request(json!({"model": "m", "messages": [{"role": "user", "content": content}], "stream": true}))
                .unwrap();
        let s = exec::chat_stream(&client, adapter.clone(), &conv, &target).await.unwrap();
        let deltas = collect(s.stream).await;
        assert_eq!(deltas.iter().any(Result::is_err), content == "broken", "call {n}");
        // The rest of the answer is read apart from the caller; give it time to arrive.
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1, "every call used the first connection");
}
