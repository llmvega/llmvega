//! Request-time credentials end to end against the mock: Google service-account OAuth (Vertex AI),
//! Azure Entra client credentials, AWS STS AssumeRole and shared-profile credentials.

use std::sync::atomic::Ordering;

use futures::StreamExt;
use lv_mock_provider::MockProvider;
use lv_providers::{ProviderRegistry, Secret, Target, exec};
use lv_types::{EmbeddingRequest, ErrorKind, FinishReason, OutputDelta, wire::openai_chat::decode_request};
use serde_json::json;

const KEY: &str = "mock-key";

fn service_account(mock: &MockProvider) -> String {
    json!({
        "type": "service_account",
        "project_id": "proj-from-sa",
        "private_key_id": "kid-1",
        "private_key": include_str!("fixtures/test-service-account-key.pem"),
        "client_email": "llmvega-test@proj-from-sa.iam.gserviceaccount.com",
        "token_uri": format!("http://{}/google/token", mock.addr),
    })
    .to_string()
}

fn vertex_target(mock: &MockProvider, model: &str) -> Target {
    let mut t = Target {
        provider: "vertex_ai".into(),
        model: model.into(),
        api_base: Some(format!("http://{}", mock.addr)),
        region: Some("us-east5".into()),
        ..Default::default()
    };
    t.credentials.insert("vertex_credentials".into(), Secret::new(service_account(mock)));
    t
}

fn conv(stream: bool) -> lv_types::Conversation {
    decode_request(json!({"model": "x", "stream": stream, "max_tokens": 50, "messages": [{"role": "user", "content": "hello cloud"}]}))
        .unwrap()
}

#[tokio::test]
async fn vertex_gemini_and_claude_with_service_account_oauth() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let vertex = reg.get("vertex_ai").unwrap();
    for model in ["gemini-2.5-flash", "claude-sonnet-4@20250514"] {
        let t = vertex_target(&mock, model);
        let res =
            exec::chat(&client, vertex.as_ref(), &conv(false), &t).await.unwrap_or_else(|e| panic!("{model}: {e}"));
        assert_eq!(res.output.text(), "Echo: hello cloud", "{model}");
        assert_eq!(res.output.choices[0].finish_reason, Some(FinishReason::Stop));
        let s = exec::chat_stream(&client, vertex.clone(), &conv(true), &t)
            .await
            .unwrap_or_else(|e| panic!("{model}: {e}"));
        let deltas: Vec<OutputDelta> = s.stream.map(Result::unwrap).collect().await;
        let text: String = deltas
            .iter()
            .filter_map(|d| if let OutputDelta::Text { text, .. } = d { Some(text.as_str()) } else { None })
            .collect();
        assert_eq!(text, "Echo: hello cloud", "{model}");
    }
    // Four calls, one token: the access token is cached across calls and models.
    assert_eq!(mock.state.tokens_issued.load(Ordering::SeqCst), 1);
    let reqs = mock.state.requests();
    let gemini = reqs.iter().find(|r| r.path.contains("gemini-2.5-flash")).unwrap();
    assert!(gemini.headers["authorization"].starts_with("Bearer ya29.mock-"));
    assert_eq!(
        gemini.headers["x-vertex-path"], "proj-from-sa/us-east5/google",
        "project falls back to the service account's"
    );
}

#[tokio::test]
async fn vertex_embeddings_and_auth_failures() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let vertex = reg.get("vertex_ai").unwrap();
    let req =
        EmbeddingRequest::from_openai(json!({"model": "e", "input": ["one two", "three"], "dimensions": 3})).unwrap();
    let out = exec::embed(&client, vertex.as_ref(), &req, &vertex_target(&mock, "text-embedding-005")).await.unwrap();
    assert_eq!(out.data.len(), 2);
    assert_eq!(out.usage.prompt_tokens, 3);

    let mut bad = vertex_target(&mock, "gemini-2.5-flash");
    bad.credentials.insert(
        "vertex_credentials".into(),
        Secret::new("{\"type\": \"service_account\", \"client_email\": \"x\", \"private_key\": \"not a key\"}"),
    );
    let err = exec::chat(&client, vertex.as_ref(), &conv(false), &bad).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Authentication);
    assert!(err.message.contains("private key"));

    let mut none = vertex_target(&mock, "gemini-2.5-flash");
    none.credentials.clear();
    if std::env::var("GOOGLE_APPLICATION_CREDENTIALS").is_err() {
        let err = exec::chat(&client, vertex.as_ref(), &conv(false), &none).await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::Authentication);
    }
    // A static access token skips the OAuth exchange entirely.
    let mut static_tok = vertex_target(&mock, "gemini-2.5-flash");
    static_tok.credentials.clear();
    static_tok.credentials.insert("access_token".into(), Secret::new("ya29.mock-static"));
    static_tok.credentials.insert("vertex_project".into(), Secret::new("p"));
    exec::chat(&client, vertex.as_ref(), &conv(false), &static_tok).await.unwrap();
}

#[tokio::test]
async fn azure_entra_client_credentials() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let mut t = Target {
        provider: "azure".into(),
        model: "mock-deployment".into(),
        api_base: Some(format!("http://{}", mock.addr)),
        ..Default::default()
    };
    for (k, v) in [
        ("azure_tenant_id", "tenant-1"),
        ("azure_client_id", "client-1"),
        ("azure_client_secret", KEY),
        ("azure_authority_host", &format!("http://{}/azure", mock.addr)),
    ] {
        t.credentials.insert(k.into(), Secret::new(v));
    }
    if std::env::var("AZURE_API_KEY").is_ok() {
        return; // an ambient API key takes precedence over Entra
    }
    for _ in 0..3 {
        let res = exec::chat(&client, reg.get("azure").unwrap().as_ref(), &conv(false), &t).await.unwrap();
        assert_eq!(res.output.text(), "Echo: hello cloud");
    }
    assert_eq!(mock.state.tokens_issued.load(Ordering::SeqCst), 1);
    let chat = mock.state.requests().into_iter().find(|r| r.path == "/v1/chat/completions").unwrap();
    assert!(!chat.headers.contains_key("api-key"));

    t.credentials.insert("azure_client_secret".into(), Secret::new("wrong"));
    t.credentials.insert("azure_client_id".into(), Secret::new("client-2"));
    let err = exec::chat(&client, reg.get("azure").unwrap().as_ref(), &conv(false), &t).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Authentication);
    assert!(err.message.contains("Invalid client secret"));
}

#[tokio::test]
async fn bedrock_assume_role_and_shared_profile() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let bedrock = reg.get("bedrock").unwrap();
    let mut t = Target {
        provider: "bedrock".into(),
        model: "anthropic.mock-v1".into(),
        api_base: Some(format!("http://{}", mock.addr)),
        region: Some("us-west-2".into()),
        ..Default::default()
    };
    for (k, v) in [
        ("aws_access_key_id", "AKIDBASE"),
        ("aws_secret_access_key", "base-secret"),
        ("aws_role_name", "arn:aws:iam::123456789012:role/bedrock-invoke"),
        ("aws_sts_endpoint", &format!("http://{}/sts", mock.addr)),
    ] {
        t.credentials.insert(k.into(), Secret::new(v));
    }
    for _ in 0..2 {
        exec::chat(&client, bedrock.as_ref(), &conv(false), &t).await.unwrap();
    }
    assert_eq!(mock.state.tokens_issued.load(Ordering::SeqCst), 1, "assumed credentials are cached");
    let reqs = mock.state.requests();
    let sts = reqs.iter().find(|r| r.path == "/sts").unwrap();
    assert_eq!(sts.body["RoleArn"], "arn:aws:iam::123456789012:role/bedrock-invoke");
    assert!(sts.headers["authorization"].contains("Credential=AKIDBASE/"));
    let call = reqs.iter().find(|r| r.path.starts_with("/model/")).unwrap();
    assert!(
        call.headers["authorization"].contains("Credential=ASIAMOCKASSUMED/"),
        "the model call uses the assumed role"
    );
    assert_eq!(call.headers["x-amz-security-token"], "assumed-session-token");

    // Shared credentials file profile.
    let dir = std::env::temp_dir().join(format!("lv-aws-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("credentials");
    std::fs::write(&file, "[other]\naws_access_key_id = AKIDOTHER\naws_secret_access_key = s\n[team]\naws_access_key_id = AKIDPROFILE\naws_secret_access_key = s2\n").unwrap();
    let mut p = Target { credentials: Default::default(), ..t.clone() };
    p.credentials.insert("aws_shared_credentials_file".into(), Secret::new(file.to_string_lossy()));
    p.credentials.insert("aws_profile_name".into(), Secret::new("team"));
    if std::env::var("AWS_ACCESS_KEY_ID").is_err() && std::env::var("AWS_BEARER_TOKEN_BEDROCK").is_err() {
        exec::chat(&client, bedrock.as_ref(), &conv(false), &p).await.unwrap();
        let last = mock.state.requests().into_iter().rev().find(|r| r.path.starts_with("/model/")).unwrap();
        assert!(last.headers["authorization"].contains("Credential=AKIDPROFILE/"));
    }
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn compat_providers_with_custom_auth_and_templated_urls() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    // Cloudflare's base URL contains ${CLOUDFLARE_ACCOUNT_ID}; point it at the mock via api_base
    // and check the template separately in the openai adapter unit tests.
    for p in ["huggingface", "cloudflare"] {
        let t = Target {
            provider: p.into(),
            model: "mock-model".into(),
            api_base: Some(format!("http://{}/v1", mock.addr)),
            api_key: Some(Secret::new(KEY)),
            ..Default::default()
        };
        let res = exec::chat(&client, reg.get(p).unwrap().as_ref(), &conv(false), &t)
            .await
            .unwrap_or_else(|e| panic!("{p}: {e}"));
        assert_eq!(res.output.text(), "Echo: hello cloud");
    }
    let t = Target {
        provider: "azure_ai".into(),
        model: "mock-model".into(),
        api_base: Some(format!("http://{}/v1", mock.addr)),
        api_key: Some(Secret::new(KEY)),
        ..Default::default()
    };
    // Azure AI sends `api-key`, which the OpenAI mock rejects; the request shape is what matters.
    let err = exec::chat(&client, reg.get("azure_ai").unwrap().as_ref(), &conv(false), &t).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Authentication);
    let last = mock.state.requests().into_iter().last().unwrap();
    assert_eq!(last.headers["api-key"], KEY);
}

fn bedrock_target(mock: &MockProvider) -> Target {
    let mut t = Target {
        provider: "bedrock".into(),
        model: "anthropic.mock-v1".into(),
        api_base: Some(format!("http://{}", mock.addr)),
        region: Some("us-east-1".into()),
        ..Default::default()
    };
    // Make sure no ambient profile or environment credentials are picked up.
    t.credentials.insert("aws_shared_credentials_file".into(), Secret::new("/nonexistent/credentials"));
    t.credentials.insert("aws_sts_endpoint".into(), Secret::new(format!("http://{}/sts", mock.addr)));
    t.credentials.insert("aws_imds_endpoint".into(), Secret::new(format!("http://{}", mock.addr)));
    t
}

fn last_model_call(mock: &MockProvider) -> lv_mock_provider::RecordedRequest {
    mock.state.requests().into_iter().rev().find(|r| r.path.starts_with("/model/")).unwrap()
}

#[tokio::test]
async fn bedrock_web_identity_and_instance_metadata() {
    if std::env::var("AWS_ACCESS_KEY_ID").is_ok() || std::env::var("AWS_BEARER_TOKEN_BEDROCK").is_ok() {
        return; // ambient credentials take precedence over these sources
    }
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let bedrock = reg.get("bedrock").unwrap();

    let dir = std::env::temp_dir().join(format!("lv-wi-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let token_file = dir.join("token");
    std::fs::write(&token_file, "eyJhbGciOi.mock.jwt\n").unwrap();
    let mut wi = bedrock_target(&mock);
    wi.credentials.insert("aws_role_name".into(), Secret::new("arn:aws:iam::1:role/irsa"));
    wi.credentials.insert("aws_web_identity_token_file".into(), Secret::new(token_file.to_string_lossy()));
    exec::chat(&client, bedrock.as_ref(), &conv(false), &wi).await.unwrap();
    assert!(last_model_call(&mock).headers["authorization"].contains("Credential=ASIAMOCKWEBIDENTITY/"));
    let sts = mock.state.requests().into_iter().find(|r| r.path == "/sts").unwrap();
    assert_eq!(sts.body["WebIdentityToken"], "eyJhbGciOi.mock.jwt");
    assert!(!sts.headers.contains_key("authorization"), "AssumeRoleWithWebIdentity is unsigned");
    std::fs::remove_dir_all(dir).ok();

    let imds = bedrock_target(&mock);
    exec::chat(&client, bedrock.as_ref(), &conv(false), &imds).await.unwrap();
    let call = last_model_call(&mock);
    assert!(call.headers["authorization"].contains("Credential=ASIAMOCKIMDS/"));
    assert_eq!(call.headers["x-amz-security-token"], "imds-creds-token");

    // In an ECS task or EKS pod, the container's credentials come before the instance's.
    let mut container = bedrock_target(&mock);
    container
        .credentials
        .insert("aws_container_credentials_uri".into(), Secret::new(format!("http://{}/ecs/credentials", mock.addr)));
    container.credentials.insert("aws_container_authorization_token".into(), Secret::new("mock-container-token"));
    exec::chat(&client, bedrock.as_ref(), &conv(false), &container).await.unwrap();
    let call = last_model_call(&mock);
    assert!(call.headers["authorization"].contains("Credential=ASIAMOCKCONTAINER/"));
    assert_eq!(call.headers["x-amz-security-token"], "container-creds-token");

    // Without the container's token the endpoint refuses, and so does the call. (Another address:
    // what was fetched from the first is kept for a while.)
    let mut refused = bedrock_target(&mock);
    let other = format!("http://{}/ecs/credentials?other", mock.addr);
    refused.credentials.insert("aws_container_credentials_uri".into(), Secret::new(other));
    let err = exec::chat(&client, bedrock.as_ref(), &conv(false), &refused).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Authentication);
    assert!(err.message.contains("container credentials answered 401"), "{}", err.message);
}

#[tokio::test]
async fn vertex_from_metadata_server() {
    if std::env::var("GOOGLE_APPLICATION_CREDENTIALS").is_ok() || std::env::var("VERTEX_PROJECT").is_ok() {
        return;
    }
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let mut t = Target {
        provider: "vertex_ai".into(),
        model: "gemini-2.5-flash".into(),
        api_base: Some(format!("http://{}", mock.addr)),
        region: Some("us-central1".into()),
        ..Default::default()
    };
    t.credentials.insert("gcp_metadata_host".into(), Secret::new(format!("http://{}", mock.addr)));
    // The vertex mock accepts tokens starting with `ya29.mock-`; the metadata mock issues `ya29.mock-gce-N`.
    for _ in 0..2 {
        exec::chat(&client, reg.get("vertex_ai").unwrap().as_ref(), &conv(false), &t).await.unwrap();
    }
    assert_eq!(mock.state.tokens_issued.load(Ordering::SeqCst), 1);
    let rec = mock.state.requests().into_iter().find(|r| r.path.contains("gemini-2.5-flash")).unwrap();
    assert_eq!(rec.headers["x-vertex-path"], "gce-project/us-central1/google", "project read from the metadata server");
}
