//! The enterprise clouds end to end against the mock: Databricks (token and OAuth M2M), Snowflake
//! Cortex (programmatic access token and key-pair JWT), SAP AI Core (service key OAuth), IBM
//! watsonx.ai (IAM API key), Amazon SageMaker (SigV4, event-stream payload parts) and OCI
//! Generative AI (signed requests).

use std::sync::atomic::Ordering;

use futures::StreamExt;
use lv_mock_provider::MockProvider;
use lv_providers::{ProviderAdapter, ProviderRegistry, Secret, Target, exec};
use lv_types::{EmbeddingRequest, ErrorKind, OutputDelta, wire::openai_chat::decode_request};
use serde_json::json;

const KEY: &str = "mock-key";
const PEM: &str = include_str!("fixtures/test-service-account-key.pem");

fn conv(stream: bool) -> lv_types::Conversation {
    decode_request(json!({"model": "x", "stream": stream, "max_tokens": 50, "messages": [{"role": "user", "content": "hello enterprise"}]}))
        .unwrap()
}

fn base(mock: &MockProvider) -> String {
    format!("http://{}", mock.addr)
}

fn target(provider: &str, model: &str, mock: &MockProvider) -> Target {
    Target { provider: provider.into(), model: model.into(), api_base: Some(base(mock)), ..Default::default() }
}

fn with(mut t: Target, creds: &[(&str, &str)]) -> Target {
    for (k, v) in creds {
        t.credentials.insert((*k).into(), Secret::new(*v));
    }
    t
}

/// A chat, then the same streamed, both answering the echo.
async fn round_trip(client: &reqwest::Client, adapter: std::sync::Arc<dyn ProviderAdapter>, t: &Target) {
    let res =
        exec::chat(client, adapter.as_ref(), &conv(false), t).await.unwrap_or_else(|e| panic!("{}: {e}", adapter.id()));
    assert_eq!(res.output.text(), "Echo: hello enterprise", "{}", adapter.id());
    assert!(res.output.usage.as_ref().unwrap().prompt_tokens > 0, "{} reports usage", adapter.id());
    let s = exec::chat_stream(client, adapter.clone(), &conv(true), t)
        .await
        .unwrap_or_else(|e| panic!("{} stream: {e}", adapter.id()));
    let deltas: Vec<OutputDelta> = s.stream.map(|d| d.unwrap_or_else(|e| panic!("stream: {e}"))).collect().await;
    let text: String = deltas
        .iter()
        .filter_map(|d| match d {
            OutputDelta::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Echo: hello enterprise", "{} stream", adapter.id());
}

fn embed_req() -> EmbeddingRequest {
    EmbeddingRequest::from_openai(json!({"model": "e", "input": ["one two", "three"]})).unwrap()
}

#[tokio::test]
async fn databricks_token_and_service_principal() {
    if std::env::var("DATABRICKS_TOKEN").is_ok() {
        return;
    }
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let dbx = reg.get("databricks").unwrap();

    let mut pat = target("databricks", "databricks-meta-llama", &mock);
    pat.api_key = Some(Secret::new(KEY));
    round_trip(&client, dbx.clone(), &pat).await;
    let out = exec::embed(&client, dbx.as_ref(), &embed_req(), &pat).await.unwrap();
    assert_eq!(out.data.len(), 2);

    let sp = with(
        target("databricks", "databricks-meta-llama", &mock),
        &[("databricks_client_id", "sp-1"), ("databricks_client_secret", KEY)],
    );
    for _ in 0..2 {
        exec::chat(&client, dbx.as_ref(), &conv(false), &sp).await.unwrap();
    }
    assert_eq!(mock.state.tokens_issued.load(Ordering::SeqCst), 1, "the token is cached");
    let call =
        mock.state.requests().into_iter().rev().find(|r| r.path == "/serving-endpoints/chat/completions").unwrap();
    assert_eq!(call.headers["authorization"], "Bearer databricks-oauth-mock");

    let wrong = with(
        target("databricks", "m", &mock),
        &[("databricks_client_id", "sp-2"), ("databricks_client_secret", "wrong")],
    );
    let err = exec::chat(&client, dbx.as_ref(), &conv(false), &wrong).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Authentication);
}

#[tokio::test]
async fn snowflake_pat_and_key_pair() {
    if std::env::var("SNOWFLAKE_PAT").is_ok() {
        return;
    }
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let sf = reg.get("snowflake").unwrap();

    let mut pat = target("snowflake", "claude-3-5-sonnet", &mock);
    pat.api_key = Some(Secret::new(KEY));
    round_trip(&client, sf.clone(), &pat).await;
    let call =
        mock.state.requests().into_iter().rev().find(|r| r.path == "/api/v2/cortex/v1/chat/completions").unwrap();
    assert_eq!(call.headers["x-snowflake-authorization-token-type"], "PROGRAMMATIC_ACCESS_TOKEN");

    let jwt = with(
        target("snowflake", "snowflake-arctic-embed-m", &mock),
        &[("snowflake_private_key", PEM), ("snowflake_account", "myorg-acct1"), ("snowflake_user", "svc_user")],
    );
    let out = exec::embed(&client, sf.as_ref(), &embed_req(), &jwt).await.unwrap();
    assert_eq!(out.data.len(), 2);
    let call = mock.state.requests().into_iter().rev().find(|r| r.path == "/api/v2/cortex/inference:embed").unwrap();
    assert_eq!(call.headers["x-snowflake-authorization-token-type"], "KEYPAIR_JWT");
    let fp = include_str!("fixtures/test-key-fingerprint.txt").trim();
    let token = call.headers["authorization"].trim_start_matches("Bearer ").to_string();
    let claims: serde_json::Value = serde_json::from_slice(
        &base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, token.split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(claims["iss"], format!("MYORG-ACCT1.SVC_USER.SHA256:{fp}"));
    assert_eq!(claims["sub"], "MYORG-ACCT1.SVC_USER");
}

#[tokio::test]
async fn sap_service_key() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let sap = reg.get("sap").unwrap();
    let key = json!({"clientid": "sb-1", "clientsecret": KEY, "url": base(&mock),
        "serviceurls": {"AI_API_URL": format!("{}/v2", base(&mock))}})
    .to_string();
    let mut t = with(target("sap", "d0123abc", &mock), &[("sap_service_key", key.as_str())]);
    t.api_base = None;
    round_trip(&client, sap.clone(), &t).await;
    let call = mock
        .state
        .requests()
        .into_iter()
        .rev()
        .find(|r| r.path.starts_with("/v2/inference/deployments/d0123abc"))
        .unwrap();
    assert_eq!(call.headers["ai-resource-group"], "default");
    assert_eq!(mock.state.tokens_issued.load(Ordering::SeqCst), 1);

    let mut bad = with(target("sap", "d", &mock), &[("sap_service_key", "{\"clientid\": \"x\"}")]);
    bad.api_base = None;
    let err = exec::chat(&client, sap.as_ref(), &conv(false), &bad).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Authentication);
}

#[tokio::test]
async fn watsonx_iam() {
    if std::env::var("WATSONX_TOKEN").is_ok() {
        return;
    }
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let wx = reg.get("watsonx").unwrap();
    let iam = format!("{}/identity/token", base(&mock));
    let mut t = with(
        target("watsonx", "ibm/granite-3-8b-instruct", &mock),
        &[("watsonx_project_id", "proj-1"), ("watsonx_iam_url", iam.as_str())],
    );
    t.api_key = Some(Secret::new(KEY));
    round_trip(&client, wx.clone(), &t).await;
    let out = exec::embed(&client, wx.as_ref(), &embed_req(), &t).await.unwrap();
    assert_eq!(out.data.len(), 2);
    assert_eq!(out.usage.prompt_tokens, 3);
    assert_eq!(mock.state.tokens_issued.load(Ordering::SeqCst), 1);
    let iam_call = mock.state.requests().into_iter().find(|r| r.path == "/identity/token").unwrap();
    assert!(iam_call.body.get("apikey").is_none());

    let mut no_project = t.clone();
    no_project.credentials.remove("watsonx_project_id");
    if std::env::var("WATSONX_PROJECT_ID").is_err() && std::env::var("WATSONX_SPACE_ID").is_err() {
        let err = exec::chat(&client, wx.as_ref(), &conv(false), &no_project).await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::BadRequest);
    }
    let mut wrong = t.clone();
    wrong.api_key = Some(Secret::new("not-the-key"));
    let err = exec::chat(&client, wx.as_ref(), &conv(false), &wrong).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Authentication);
}

#[tokio::test]
async fn sagemaker_signed_and_streamed_in_pieces() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let sm = reg.get("sagemaker").unwrap();
    let mut t = with(
        target("sagemaker", "llama-endpoint", &mock),
        &[
            ("aws_access_key_id", "AKIDMOCK"),
            ("aws_secret_access_key", "secret"),
            ("aws_shared_credentials_file", "/nonexistent/credentials"),
        ],
    );
    t.region = Some("eu-west-1".into());
    round_trip(&client, sm.clone(), &t).await;
    let call =
        mock.state.requests().into_iter().rev().find(|r| r.path.starts_with("/endpoints/llama-endpoint/")).unwrap();
    assert!(call.headers["authorization"].contains("/eu-west-1/sagemaker/aws4_request"));
    let out = exec::embed(&client, sm.as_ref(), &embed_req(), &t).await.unwrap();
    assert_eq!(out.data.len(), 2);

    // A model's error, wrapped by SageMaker as a 424, keeps its own status.
    let failing = Target { model: "fail-429-llama".into(), ..t.clone() };
    let err = exec::chat(&client, sm.as_ref(), &conv(false), &failing).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::RateLimit);
}

#[tokio::test]
async fn oci_signed_requests() {
    let mock = MockProvider::start(KEY).await;
    let client = lv_http::build_client().unwrap();
    let reg = ProviderRegistry::builtin();
    let oci = reg.get("oci").unwrap();
    let t = with(
        target("oci", "meta.llama-3.3-70b-instruct", &mock),
        &[
            ("oci_private_key", PEM),
            ("oci_tenancy", "ocid1.tenancy.oc1..mock"),
            ("oci_user", "ocid1.user.oc1..mock"),
            ("oci_fingerprint", "aa:bb:cc"),
            ("oci_compartment_id", "ocid1.compartment.oc1..mock"),
        ],
    );
    round_trip(&client, oci.clone(), &t).await;
    let call = mock.state.requests().into_iter().rev().find(|r| r.path == "/20231130/actions/chat").unwrap();
    assert!(call.headers["authorization"].contains("keyId=\"ocid1.tenancy.oc1..mock/ocid1.user.oc1..mock/aa:bb:cc\""));
    assert_eq!(call.body["compartmentId"], "ocid1.compartment.oc1..mock");
    let out = exec::embed(&client, oci.as_ref(), &embed_req(), &t).await.unwrap();
    assert_eq!(out.data.len(), 2);

    let mut unsigned = t.clone();
    unsigned.credentials.remove("oci_private_key");
    if std::env::var("OCI_PRIVATE_KEY").is_err() && std::env::var("OCI_PRIVATE_KEY_PATH").is_err() {
        let err = exec::chat(&client, oci.as_ref(), &conv(false), &unsigned).await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::Authentication);
    }
}
