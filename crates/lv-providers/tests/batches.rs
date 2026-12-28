//! Bedrock and Vertex AI batches end to end against the mock, through `batches` as the gateway
//! calls it: the requests go up to the bucket, the job is made, looked at, and its results read
//! back as OpenAI results lines under the callers' ids.

use lv_mock_provider::MockProvider;
use lv_providers::{ProviderRegistry, Secret, Target, batches};
use lv_types::ErrorKind;
use serde_json::{Value, json};

const KEY: &str = "mock-key";

fn chat_lines(ids: &[&str], texts: &[&str]) -> Vec<Value> {
    ids.iter()
        .zip(texts)
        .map(|(id, t)| {
            json!({"custom_id": id, "method": "POST", "url": "/v1/chat/completions",
                   "body": {"model": "alias", "max_tokens": 20, "messages": [{"role": "user", "content": t}]}})
        })
        .collect()
}

fn bedrock(mock: &MockProvider) -> Target {
    let mut t = Target {
        provider: "bedrock".into(),
        model: "anthropic.claude-sonnet-4-5-v1:0".into(),
        region: Some("us-east-1".into()),
        ..Default::default()
    };
    let root = format!("http://{}/cloud-batches", mock.addr);
    for (k, v) in [
        ("aws_access_key_id", "AKIDMOCK".to_string()),
        ("aws_secret_access_key", "mock-secret".to_string()),
        ("batch_s3_uri", "s3://my-bucket/batches".to_string()),
        ("batch_role_arn", "arn:aws:iam::111122223333:role/batch".to_string()),
        ("batch_s3_endpoint", format!("{root}/s3")),
        ("bedrock_control_base", format!("{root}/bedrock")),
    ] {
        t.credentials.insert(k.into(), Secret::new(v));
    }
    t
}

fn vertex(mock: &MockProvider) -> Target {
    let mut t = Target {
        provider: "vertex_ai".into(),
        model: "gemini-2.5-flash".into(),
        api_base: Some(format!("http://{}/cloud-batches/vertex", mock.addr)),
        region: Some("us-central1".into()),
        ..Default::default()
    };
    for (k, v) in [
        ("access_token", KEY.to_string()),
        ("vertex_project", "proj".to_string()),
        ("batch_gcs_uri", "gs://my-bucket/batches".to_string()),
        ("gcs_base", format!("http://{}/cloud-batches/gcs", mock.addr)),
    ] {
        t.credentials.insert(k.into(), Secret::new(v));
    }
    t
}

/// Submits, looks until the end, and reads the results: (look, output lines, error lines).
async fn run(t: &Target, lines: &[Value]) -> (batches::Look, Vec<Value>, Vec<Value>) {
    let client = lv_http::build_client().unwrap();
    let adapter = ProviderRegistry::builtin().get(&t.provider).unwrap();
    let started =
        batches::submit(&client, adapter.as_ref(), t, lines, "/v1/chat/completions", "24h", None).await.unwrap();
    assert_eq!(started.status, "validating");
    let look = batches::look(&client, adapter.as_ref(), t, &started.id).await.unwrap();
    assert!(look.ended(), "{look:?}");
    let ids: Vec<String> = lines.iter().map(|l| l["custom_id"].as_str().unwrap().to_string()).collect();
    let results = batches::results(&client, adapter.as_ref(), t, &started.id, &look, &ids).await.unwrap();
    let parse = |b: Option<bytes::Bytes>| -> Vec<Value> {
        b.map(|b| String::from_utf8_lossy(&b).lines().map(|l| serde_json::from_str(l).unwrap()).collect())
            .unwrap_or_default()
    };
    (look, parse(results.output), parse(results.errors))
}

fn ids_of(lines: &[Value]) -> Vec<&str> {
    lines.iter().map(|l| l["custom_id"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn a_bedrock_batch_goes_through_s3() {
    let mock = MockProvider::start(KEY).await;
    let t = bedrock(&mock);
    let lines = chat_lines(&["a b", "c/d", "e"], &["hi", "please fail", "there"]);
    let (look, ok, failed) = run(&t, &lines).await;
    assert_eq!(look.status, "completed");
    assert_eq!(ids_of(&ok), ["a b", "e"]);
    assert_eq!(ok[1]["response"]["body"]["choices"][0]["message"]["content"], "echo: there");
    assert_eq!(ok[0]["response"]["body"]["usage"]["prompt_tokens"], 10);
    assert_eq!((ids_of(&failed), failed[0]["response"]["status_code"].clone()), (vec!["c/d"], json!(400)));

    let put = &mock.state.requests().into_iter().find(|r| r.path == "/cloud-batches/s3/put").unwrap();
    assert!(put.body["key"].as_str().unwrap().starts_with("batches/llmvega-"), "{}", put.body);
    let created = mock.state.requests().into_iter().find(|r| r.path == "/cloud-batches/bedrock/create").unwrap().body;
    assert_eq!(created["roleArn"], "arn:aws:iam::111122223333:role/batch");
    assert_eq!(created["modelId"], "anthropic.claude-sonnet-4-5-v1:0");

    // Without a bucket, it says which settings it needs.
    let mut none = t.clone();
    none.credentials.remove("batch_s3_uri");
    let client = lv_http::build_client().unwrap();
    let adapter = ProviderRegistry::builtin().get("bedrock").unwrap();
    let e = batches::submit(&client, adapter.as_ref(), &none, &lines, "/v1/chat/completions", "24h", None)
        .await
        .unwrap_err();
    assert!(e.message.contains("batch_s3_uri"), "{}", e.message);
    // A model it cannot write requests for is refused before anything is uploaded.
    let mut llama = t.clone();
    llama.model = "meta.llama3-70b".into();
    let e = batches::submit(&client, adapter.as_ref(), &llama, &lines, "/v1/chat/completions", "24h", None)
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::UnsupportedParams);
}

#[tokio::test]
async fn a_bedrock_batch_can_be_stopped() {
    let mock = MockProvider::start(KEY).await;
    let t = bedrock(&mock);
    let client = lv_http::build_client().unwrap();
    let adapter = ProviderRegistry::builtin().get("bedrock").unwrap();
    let lines = chat_lines(&["a"], &["hi"]);
    let started =
        batches::submit(&client, adapter.as_ref(), &t, &lines, "/v1/chat/completions", "24h", None).await.unwrap();
    assert!(started.id.starts_with("arn:aws:bedrock:"));
    assert_eq!(batches::cancel(&client, adapter.as_ref(), &t, &started.id).await.unwrap().status, "cancelling");
    assert_eq!(batches::look(&client, adapter.as_ref(), &t, &started.id).await.unwrap().status, "cancelled");
}

#[tokio::test]
async fn a_vertex_batch_goes_through_cloud_storage() {
    let mock = MockProvider::start(KEY).await;
    let t = vertex(&mock);
    let lines = chat_lines(&["one", "two", "three"], &["hi", "please fail", "there"]);
    let (look, ok, failed) = run(&t, &lines).await;
    assert_eq!(look.status, "completed");
    assert_eq!(look.request_counts, Some(json!({"total": 3, "completed": 2, "failed": 1})));
    assert_eq!(ids_of(&ok), ["one", "three"]);
    assert_eq!(ok[0]["response"]["body"]["choices"][0]["message"]["content"], "echo: hi");
    assert_eq!(ok[0]["response"]["body"]["usage"]["completion_tokens"], 2);
    assert_eq!(ids_of(&failed), ["two"]);
    let created = mock.state.requests().into_iter().find(|r| r.path == "/cloud-batches/vertex/create").unwrap().body;
    assert_eq!(created["model"], "publishers/google/models/gemini-2.5-flash");

    let client = lv_http::build_client().unwrap();
    let adapter = ProviderRegistry::builtin().get("vertex_ai").unwrap();
    let started =
        batches::submit(&client, adapter.as_ref(), &t, &lines, "/v1/chat/completions", "24h", None).await.unwrap();
    assert_eq!(batches::cancel(&client, adapter.as_ref(), &t, &started.id).await.unwrap().status, "cancelling");
    assert_eq!(batches::look(&client, adapter.as_ref(), &t, &started.id).await.unwrap().status, "cancelled");

    let mut claude = t.clone();
    claude.model = "claude-sonnet-4-5".into();
    let e = batches::submit(&client, adapter.as_ref(), &claude, &lines, "/v1/chat/completions", "24h", None)
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::UnsupportedParams);
}
