//! Embedding and rerank providers end to end against the mock, through `exec::embed` and
//! `exec::rerank` as the gateway calls them.

use lv_mock_provider::MockProvider;
use lv_providers::{ProviderRegistry, Secret, Target, exec};
use lv_types::{EmbeddingRequest, EmbeddingVector, ErrorKind, RerankRequest};
use serde_json::{Value, json};

const KEY: &str = "mock-key";

fn target(provider: &str, model: &str, mock: &MockProvider, base: &str) -> Target {
    Target {
        provider: provider.into(),
        model: model.into(),
        api_base: Some(format!("http://{}/retrieval/{base}", mock.addr)),
        api_key: Some(Secret::new(KEY)),
        ..Default::default()
    }
}

fn aws(mut t: Target) -> Target {
    t.api_key = None;
    t.region = Some("us-east-1".into());
    t.credentials.insert("aws_access_key_id".into(), Secret::new("AKIDMOCK"));
    t.credentials.insert("aws_secret_access_key".into(), Secret::new("mock-secret"));
    t
}

fn recorded(mock: &MockProvider, path: &str) -> Vec<lv_mock_provider::RecordedRequest> {
    mock.state.requests().into_iter().filter(|r| r.path == path).collect()
}

fn rerank_req(top_n: Option<u32>) -> RerankRequest {
    RerankRequest::from_json(json!({
        "model": "alias",
        "query": "red apples",
        "documents": ["green pears", "red apples and red cherries", "apples"],
        "top_n": top_n,
    }))
    .unwrap()
}

fn embed_req(body: Value) -> EmbeddingRequest {
    EmbeddingRequest::from_openai(body).unwrap()
}

async fn rerank(t: &Target, req: &RerankRequest) -> Result<lv_types::RerankOutput, lv_types::LvError> {
    let client = lv_http::build_client().unwrap();
    let adapter = ProviderRegistry::builtin().get(&t.provider).unwrap();
    exec::rerank(&client, adapter.as_ref(), req, t).await
}

async fn embed(t: &Target, req: &EmbeddingRequest) -> Result<lv_types::EmbeddingOutput, lv_types::LvError> {
    let client = lv_http::build_client().unwrap();
    let adapter = ProviderRegistry::builtin().get(&t.provider).unwrap();
    exec::embed(&client, adapter.as_ref(), req, t).await
}

fn order(out: &lv_types::RerankOutput) -> Vec<u32> {
    out.results.iter().map(|r| r.index).collect()
}

fn firsts(out: &lv_types::EmbeddingOutput) -> Vec<f32> {
    out.data
        .iter()
        .map(|v| match v {
            EmbeddingVector::Float(f) => f[0],
            other => panic!("expected floats, got {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn compat_rerank_in_both_shapes() {
    let mock = MockProvider::start(KEY).await;
    // Voyage: `top_k` asked, `data` answered; every document comes back and is cut to top_n.
    let out = rerank(&target("voyage", "rerank-2.5", &mock, "voyage"), &rerank_req(Some(2))).await.unwrap();
    assert_eq!(order(&out), vec![1, 2]);
    assert!(out.input_tokens.unwrap() > 0);
    let sent = &recorded(&mock, "/retrieval/voyage/rerank")[0].body;
    assert_eq!((sent["top_k"].clone(), sent["model"].clone()), (json!(2), json!("rerank-2.5")));

    // Jina, Together, Infinity: Cohere's shape.
    for provider in ["jina_ai", "together_ai", "infinity", "fireworks_ai"] {
        let out = rerank(&target(provider, "reranker", &mock, "cohere"), &rerank_req(None)).await.unwrap();
        assert_eq!(order(&out), vec![1, 2, 0], "{provider}");
    }
    let sent = &recorded(&mock, "/retrieval/cohere/rerank")[0].body;
    assert_eq!(sent["return_documents"], false);

    // A wrong key is the provider's refusal.
    let mut bad = target("jina_ai", "reranker", &mock, "cohere");
    bad.api_key = Some(Secret::new("wrong"));
    assert_eq!(rerank(&bad, &rerank_req(None)).await.unwrap_err().kind, ErrorKind::Authentication);

    // A compatible provider without rerank says so before calling.
    let none = target("groq", "m", &mock, "cohere");
    assert_eq!(rerank(&none, &rerank_req(None)).await.unwrap_err().kind, ErrorKind::UnsupportedParams);
}

#[tokio::test]
async fn voyage_embeddings_take_output_dimension() {
    let mock = MockProvider::start(KEY).await;
    let t = target("voyage", "voyage-3.5", &mock, "voyage");
    let out = embed(&t, &embed_req(json!({"model": "a", "input": ["one two", "three"], "dimensions": 3, "user": "u"})))
        .await
        .unwrap();
    assert_eq!(firsts(&out), vec![7.0, 5.0]);
    assert!(matches!(&out.data[0], EmbeddingVector::Float(f) if f.len() == 3));
    // Voyage reports only total tokens, which are the input's.
    assert_eq!((out.usage.prompt_tokens, out.usage.estimated), (3, false));
}

#[tokio::test]
async fn bedrock_titan_and_nova_embed_one_text_a_call() {
    let mock = MockProvider::start(KEY).await;
    let titan = aws(target("bedrock", "amazon.titan-embed-text-v2:0", &mock, "bedrock"));
    let inputs: Vec<String> = (1..=10).map(|n| "w ".repeat(n).trim_end().to_string()).collect();
    let out = embed(&titan, &embed_req(json!({"model": "a", "input": inputs, "dimensions": 256}))).await.unwrap();
    // In the order asked, though the calls run side by side.
    assert_eq!(firsts(&out), (1..=10).map(|n| (2 * n - 1) as f32).collect::<Vec<_>>());
    assert!(matches!(&out.data[0], EmbeddingVector::Float(f) if f.len() == 256));
    assert_eq!((out.usage.prompt_tokens, out.usage.estimated), (55, false));
    let calls = recorded(&mock, "/retrieval/bedrock/invoke");
    assert_eq!(calls.len(), 10);
    assert_eq!(calls[0].body["model"], "amazon.titan-embed-text-v2:0");

    let nova = aws(target("bedrock", "amazon.nova-2-multimodal-embeddings-v1:0", &mock, "bedrock"));
    let out = embed(&nova, &embed_req(json!({"model": "a", "input": ["ab", "abcd"]}))).await.unwrap();
    assert_eq!(firsts(&out), vec![2.0, 4.0]);
    // Nova reports no tokens, so they are estimated.
    assert!(out.usage.estimated);
}

#[tokio::test]
async fn bedrock_cohere_embeds_96_texts_a_call() {
    let mock = MockProvider::start(KEY).await;
    let t = aws(target("bedrock", "cohere.embed-english-v3", &mock, "bedrock"));
    let inputs: Vec<String> = (0..100).map(|n| "x".repeat(n % 7 + 1)).collect();
    let out =
        embed(&t, &embed_req(json!({"model": "a", "input": inputs, "input_type": "search_query"}))).await.unwrap();
    assert_eq!(firsts(&out), (0..100).map(|n| (n % 7 + 1) as f32).collect::<Vec<_>>());
    let calls = recorded(&mock, "/retrieval/bedrock/invoke");
    let sizes: Vec<usize> = calls.iter().map(|c| c.body["body"]["texts"].as_array().unwrap().len()).collect();
    assert_eq!(sizes.iter().sum::<usize>(), 100);
    assert!(sizes.contains(&96) && sizes.contains(&4));
    assert_eq!(calls[0].body["body"]["input_type"], "search_query");

    let other = aws(target("bedrock", "meta.llama3", &mock, "bedrock"));
    let e = embed(&other, &embed_req(json!({"model": "a", "input": "x"}))).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::UnsupportedParams);
}

#[tokio::test]
async fn bedrock_rerank_is_signed() {
    let mock = MockProvider::start(KEY).await;
    let t = aws(target("bedrock", "amazon.rerank-v1:0", &mock, "bedrock"));
    let out = rerank(&t, &rerank_req(Some(2))).await.unwrap();
    assert_eq!(order(&out), vec![1, 2]);
    let sent = &recorded(&mock, "/retrieval/bedrock/rerank")[0].body;
    assert_eq!(
        sent.pointer("/rerankingConfiguration/bedrockRerankingConfiguration/modelConfiguration/modelArn"),
        Some(&json!("arn:aws:bedrock:us-east-1::foundation-model/amazon.rerank-v1:0"))
    );
    let mut unsigned = t.clone();
    unsigned.credentials.clear();
    unsigned.api_key = Some(Secret::new("not-a-bedrock-key"));
    assert_eq!(rerank(&unsigned, &rerank_req(None)).await.unwrap_err().kind, ErrorKind::PermissionDenied);
}

#[tokio::test]
async fn vertex_rerank_through_the_ranking_api() {
    let mock = MockProvider::start(KEY).await;
    let mut t = target("vertex_ai", "semantic-ranker-default@latest", &mock, "vertex");
    t.api_key = None;
    t.credentials.insert("access_token".into(), Secret::new(KEY));
    t.credentials.insert("vertex_project".into(), Secret::new("proj"));
    let out = rerank(&t, &rerank_req(Some(5))).await.unwrap();
    // A record that scores nothing is left out of the answer.
    assert_eq!(order(&out), vec![1, 2]);
    let sent = &recorded(&mock, "/retrieval/vertex/rank")[0].body;
    assert_eq!(sent["project"], "proj");
    assert_eq!(sent["body"]["records"][1], json!({"id": "1", "content": "red apples and red cherries"}));
    assert_eq!(sent["body"]["topN"], 5);
}
