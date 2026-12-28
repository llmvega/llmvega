//! Batches in OpenAI's shape on the providers that run them: OpenAI and Azure OpenAI natively, and
//! Anthropic's Message Batches, Bedrock batch inference and Vertex AI batch prediction, which are
//! translated both ways.
//!
//! A batch is submitted with OpenAI batch lines, looked at until it ends, and its results read back
//! as OpenAI results lines (one with a 2xx `response` per success, kept as the output file, and one
//! per failure, kept as the error file), each under the caller's own `custom_id`. Providers that
//! limit custom ids are sent `lv-<n>`, the request's place in the file, and given the ids back here.
//!
//! Anthropic, Bedrock and Vertex take chat completions only. Bedrock reads and writes its files in
//! S3 and Vertex in Cloud Storage, so their deployments name a place for them:
//! `credentials.batch_s3_uri` (`s3://bucket/prefix`) and `credentials.batch_role_arn`, the role
//! Bedrock assumes to reach it, or `credentials.batch_gcs_uri` (`gs://bucket/prefix`).

use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use lv_types::{ErrorKind, LvError, TransformReport, wire::openai_chat};
use serde_json::{Value, json};

use crate::{ProviderAdapter, Target, anthropic, bedrock, exec, gemini, sigv4, vertex::VertexAdapter};

/// A batch started at a provider.
#[derive(Debug, Clone)]
pub struct Started {
    /// The provider's id for the batch (a job ARN or resource name for the clouds).
    pub id: String,
    /// What holds the requests there: a file id, or the uploaded file's address.
    pub input: String,
    /// In OpenAI's words: `validating`, `in_progress`, …
    pub status: String,
}

/// How a batch stands.
#[derive(Debug, Clone, Default)]
pub struct Look {
    /// In OpenAI's words; `completed`, `failed`, `expired` and `cancelled` are the end.
    pub status: String,
    pub request_counts: Option<Value>,
    pub errors: Option<Value>,
    /// The provider's own answer, which [`results`] reads.
    pub raw: Value,
}

/// An ended batch's results as OpenAI results lines.
#[derive(Debug, Clone, Default)]
pub struct Results {
    pub output: Option<Bytes>,
    pub errors: Option<Bytes>,
}

const ENDED: [&str; 4] = ["completed", "failed", "expired", "cancelled"];

impl Look {
    pub fn ended(&self) -> bool {
        ENDED.contains(&self.status.as_str())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    OpenAi,
    Anthropic,
    Bedrock,
    Vertex,
}

fn kind_of(target: &Target) -> Result<Kind, LvError> {
    match target.provider.as_str() {
        "openai" | "azure" => Ok(Kind::OpenAi),
        "anthropic" => Ok(Kind::Anthropic),
        "bedrock" => Ok(Kind::Bedrock),
        "vertex_ai" => Ok(Kind::Vertex),
        other => Err(LvError::new(
            ErrorKind::UnsupportedParams,
            format!("batches go to OpenAI, Azure OpenAI, Anthropic, Bedrock or Vertex AI deployments, not {other}"),
        )),
    }
}

/// Whether `provider` runs batches.
pub fn supported(provider: &str) -> bool {
    matches!(provider, "openai" | "azure" | "anthropic" | "bedrock" | "vertex_ai")
}

fn unreadable(target: &Target, what: &str) -> LvError {
    LvError::new(ErrorKind::ApiConnection, format!("the provider's {what} could not be read"))
        .with_provider(&target.provider)
        .with_model(&target.model)
}

fn nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

/// The id a provider that limits them is sent for the request at `n`.
fn our_id(n: usize) -> String {
    format!("lv-{n}")
}

fn place_of(id: &str) -> Option<usize> {
    id.strip_prefix("lv-")?.parse().ok()
}

/// Sends one request and answers the body; a refusal is the provider's error.
async fn send(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    method: reqwest::Method,
    url: &str,
    headers: &[(String, String)],
    body: Option<(Vec<u8>, &str)>,
) -> Result<Bytes, LvError> {
    let mut rb = client.request(method, url);
    for (k, v) in headers.iter().filter(|(k, _)| !k.eq_ignore_ascii_case("content-type")) {
        rb = rb.header(k, v);
    }
    if let Some((bytes, content_type)) = body {
        rb = rb.header("content-type", content_type).body(bytes);
    }
    let timeout = target.timeout.unwrap_or(exec::DEFAULT_TIMEOUT);
    let resp = rb.timeout(timeout).send().await.map_err(|e| exec::transport_error(e, target))?;
    if !resp.status().is_success() {
        return Err(exec::upstream_error(adapter, resp, target).await);
    }
    resp.bytes().await.map_err(|e| exec::transport_error(e, target))
}

fn json_of(bytes: &[u8], target: &Target, what: &str) -> Result<Value, LvError> {
    serde_json::from_slice(bytes).map_err(|_| unreadable(target, what))
}

/// A chat completion request as the conversation the adapters encode.
fn conversation(line: &Value) -> Result<lv_types::Conversation, LvError> {
    let at = line["custom_id"].as_str().unwrap_or_default();
    openai_chat::decode_request(line["body"].clone())
        .map_err(|e| LvError::bad_request(format!("request `{at}`: {}", e.message)))
}

fn chat_only(lines: &[Value], target: &Target) -> Result<(), LvError> {
    match lines.iter().find(|l| l["url"] != "/v1/chat/completions") {
        Some(l) => Err(LvError::new(
            ErrorKind::UnsupportedParams,
            format!(
                "{} batches take chat completions only, and `{}` calls {}",
                target.provider, l["custom_id"], l["url"]
            ),
        )),
        None => Ok(()),
    }
}

/// One OpenAI results line for a success.
fn success_line(custom_id: &str, n: usize, body: Value) -> Value {
    json!({
        "id": format!("batch_req_{n}"), "custom_id": custom_id,
        "response": {"status_code": 200, "request_id": "", "body": body}, "error": null,
    })
}

/// One OpenAI results line for a failure.
fn failure_line(custom_id: &str, n: usize, status: u16, code: &str, message: &str) -> Value {
    json!({
        "id": format!("batch_req_{n}"), "custom_id": custom_id,
        "response": {"status_code": status, "request_id": "", "body": {"error": {"message": message, "type": code, "code": code}}},
        "error": null,
    })
}

fn to_jsonl(lines: &[Value]) -> Option<Bytes> {
    if lines.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for l in lines {
        out.extend(serde_json::to_vec(l).unwrap_or_default());
        out.push(b'\n');
    }
    Some(out.into())
}

/// Sorts results lines into the output and error files, in the order the requests were made.
fn split(mut lines: Vec<(usize, Value)>) -> Results {
    lines.sort_by_key(|(n, _)| *n);
    let (ok, failed): (Vec<_>, Vec<_>) = lines.into_iter().map(|(_, l)| l).partition(|l| {
        l.pointer("/response/status_code").and_then(Value::as_u64).is_some_and(|s| (200..300).contains(&s))
    });
    Results { output: to_jsonl(&ok), errors: to_jsonl(&failed) }
}

fn counts(total: u64, completed: u64, failed: u64) -> Value {
    json!({"total": total, "completed": completed, "failed": failed})
}

// ---------------------------------------------------------------------------------------------
// The calls
// ---------------------------------------------------------------------------------------------

/// Hands `lines` (OpenAI batch lines, each `body.model` the caller's) to the deployment and starts
/// the batch there.
pub async fn submit(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    lines: &[Value],
    endpoint: &str,
    completion_window: &str,
    metadata: Option<&Value>,
) -> Result<Started, LvError> {
    let kind = kind_of(target)?;
    let target = &*exec::prepare(client, adapter, target).await?;
    match kind {
        Kind::OpenAi => openai_submit(client, adapter, target, lines, endpoint, completion_window, metadata).await,
        Kind::Anthropic => anthropic_submit(client, adapter, target, lines).await,
        Kind::Bedrock => bedrock_submit(client, adapter, target, lines).await,
        Kind::Vertex => vertex_submit(client, adapter, target, lines).await,
    }
}

/// Asks the provider how the batch `id` stands.
pub async fn look(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    id: &str,
) -> Result<Look, LvError> {
    let kind = kind_of(target)?;
    let target = &*exec::prepare(client, adapter, target).await?;
    match kind {
        Kind::OpenAi => {
            let (bytes, _) = exec::native_call(
                client,
                adapter,
                target,
                reqwest::Method::GET,
                &format!("batches/{id}"),
                &exec::NativeBody::None,
            )
            .await?;
            Ok(openai_look(json_of(&bytes, target, "batch")?))
        }
        Kind::Anthropic => {
            let (url, headers) = adapter.anthropic_endpoint(target, &format!("messages/batches/{id}"))?;
            let raw = json_of(
                &send(client, adapter, target, reqwest::Method::GET, &url, &headers, None).await?,
                target,
                "batch",
            )?;
            Ok(anthropic_look(raw))
        }
        Kind::Bedrock => {
            let path = format!("model-invocation-job/{}", sigv4::uri_encode(id, false));
            let (url, headers) = bedrock_control(target, "GET", &path, b"")?;
            let raw = json_of(
                &send(client, adapter, target, reqwest::Method::GET, &url, &headers, None).await?,
                target,
                "job",
            )?;
            Ok(bedrock_look(raw))
        }
        Kind::Vertex => {
            let (url, headers) = adapter.pass_through(target, "GET", &format!("v1/{id}"), b"")?;
            let raw = json_of(
                &send(client, adapter, target, reqwest::Method::GET, &url, &headers, None).await?,
                target,
                "job",
            )?;
            Ok(vertex_look(raw))
        }
    }
}

/// An ended batch's results, as OpenAI results lines under the callers' ids. `custom_ids` are the
/// batch's requests' ids in the order they were submitted.
pub async fn results(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    id: &str,
    look: &Look,
    custom_ids: &[String],
) -> Result<Results, LvError> {
    let kind = kind_of(target)?;
    let target = &*exec::prepare(client, adapter, target).await?;
    match kind {
        Kind::OpenAi => {
            let fetch = |file: Option<String>| async move {
                match file {
                    None => Ok::<_, LvError>(None),
                    Some(f) => {
                        let (bytes, _) = exec::native_call(
                            client,
                            adapter,
                            target,
                            reqwest::Method::GET,
                            &format!("files/{f}/content"),
                            &exec::NativeBody::None,
                        )
                        .await?;
                        Ok(Some(bytes))
                    }
                }
            };
            let file = |k: &str| look.raw.get(k).and_then(Value::as_str).map(String::from);
            Ok(Results { output: fetch(file("output_file_id")).await?, errors: fetch(file("error_file_id")).await? })
        }
        Kind::Anthropic => anthropic_results(client, adapter, target, id, custom_ids).await,
        Kind::Bedrock => bedrock_results(client, adapter, target, id, &look.raw, custom_ids).await,
        Kind::Vertex => vertex_results(client, adapter, target, &look.raw, custom_ids).await,
    }
}

/// Asks the provider to cancel the batch `id`; it is `cancelling` until a later look says it ended.
pub async fn cancel(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    id: &str,
) -> Result<Look, LvError> {
    let kind = kind_of(target)?;
    let target = &*exec::prepare(client, adapter, target).await?;
    let cancelling = |raw: Value| Look { status: "cancelling".into(), raw, ..Default::default() };
    match kind {
        Kind::OpenAi => {
            let (bytes, _) = exec::native_call(
                client,
                adapter,
                target,
                reqwest::Method::POST,
                &format!("batches/{id}/cancel"),
                &exec::NativeBody::None,
            )
            .await?;
            Ok(openai_look(json_of(&bytes, target, "batch")?))
        }
        Kind::Anthropic => {
            let (url, headers) = adapter.anthropic_endpoint(target, &format!("messages/batches/{id}/cancel"))?;
            let raw = json_of(
                &send(client, adapter, target, reqwest::Method::POST, &url, &headers, None).await?,
                target,
                "batch",
            )?;
            Ok(anthropic_look(raw))
        }
        Kind::Bedrock => {
            let path = format!("model-invocation-job/{}/stop", sigv4::uri_encode(id, false));
            let (url, headers) = bedrock_control(target, "POST", &path, b"")?;
            send(
                client,
                adapter,
                target,
                reqwest::Method::POST,
                &url,
                &headers,
                Some((Vec::new(), "application/json")),
            )
            .await?;
            Ok(cancelling(Value::Null))
        }
        Kind::Vertex => {
            let (url, headers) = adapter.pass_through(target, "POST", &format!("v1/{id}:cancel"), b"{}")?;
            send(
                client,
                adapter,
                target,
                reqwest::Method::POST,
                &url,
                &headers,
                Some((b"{}".to_vec(), "application/json")),
            )
            .await?;
            Ok(cancelling(Value::Null))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// OpenAI and Azure OpenAI
// ---------------------------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn openai_submit(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    lines: &[Value],
    endpoint: &str,
    completion_window: &str,
    metadata: Option<&Value>,
) -> Result<Started, LvError> {
    let mut file = Vec::new();
    for line in lines {
        let mut line = line.clone();
        line["body"]["model"] = Value::String(target.model.clone());
        file.extend(serde_json::to_vec(&line).unwrap_or_default());
        file.push(b'\n');
    }
    let upload = exec::NativeBody::Multipart(vec![
        ("purpose".into(), exec::FormValue::Text("batch".into())),
        (
            "file".into(),
            exec::FormValue::File {
                filename: "batch.jsonl".into(),
                content_type: Some("application/jsonl".into()),
                data: file.into(),
            },
        ),
    ]);
    let (uploaded, _) = exec::native_call(client, adapter, target, reqwest::Method::POST, "files", &upload).await?;
    let uploaded = json_of(&uploaded, target, "file")?;
    let file_id = uploaded.get("id").and_then(Value::as_str).ok_or_else(|| unreadable(target, "file"))?;
    let mut create = json!({"input_file_id": file_id, "endpoint": endpoint, "completion_window": completion_window});
    if let Some(m) = metadata {
        create["metadata"] = m.clone();
    }
    let (batch, _) =
        exec::native_call(client, adapter, target, reqwest::Method::POST, "batches", &exec::NativeBody::Json(create))
            .await?;
    let batch = json_of(&batch, target, "batch")?;
    Ok(Started {
        id: batch.get("id").and_then(Value::as_str).ok_or_else(|| unreadable(target, "batch"))?.to_string(),
        input: file_id.to_string(),
        status: batch.get("status").and_then(Value::as_str).unwrap_or("validating").to_string(),
    })
}

fn openai_look(raw: Value) -> Look {
    Look {
        status: raw.get("status").and_then(Value::as_str).unwrap_or("validating").to_string(),
        request_counts: raw.get("request_counts").cloned(),
        errors: raw.get("errors").filter(|e| !e.is_null()).cloned(),
        raw,
    }
}

// ---------------------------------------------------------------------------------------------
// Anthropic Message Batches
// ---------------------------------------------------------------------------------------------

async fn anthropic_submit(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    lines: &[Value],
) -> Result<Started, LvError> {
    chat_only(lines, target)?;
    let mut requests = Vec::with_capacity(lines.len());
    for (n, line) in lines.iter().enumerate() {
        let mut report = TransformReport::default();
        let mut params = anthropic::encode_request(&conversation(line)?, &target.model, &mut report);
        if let Some(o) = params.as_object_mut() {
            o.remove("stream");
        }
        requests.push(json!({"custom_id": our_id(n), "params": params}));
    }
    let (url, headers) = adapter.anthropic_endpoint(target, "messages/batches")?;
    let body = serde_json::to_vec(&json!({"requests": requests})).unwrap_or_default();
    let answer =
        send(client, adapter, target, reqwest::Method::POST, &url, &headers, Some((body, "application/json"))).await?;
    let raw = json_of(&answer, target, "batch")?;
    let id = raw.get("id").and_then(Value::as_str).ok_or_else(|| unreadable(target, "batch"))?.to_string();
    Ok(Started { input: id.clone(), id, status: anthropic_look(raw).status })
}

fn anthropic_look(raw: Value) -> Look {
    let n = |k: &str| raw.pointer(&format!("/request_counts/{k}")).and_then(Value::as_u64).unwrap_or(0);
    let (processing, succeeded) = (n("processing"), n("succeeded"));
    let failed = n("errored") + n("canceled") + n("expired");
    let cancel_asked = raw.get("cancel_initiated_at").is_some_and(|v| !v.is_null());
    let status = match raw.get("processing_status").and_then(Value::as_str) {
        Some("ended") if cancel_asked => "cancelled",
        Some("ended") => "completed",
        Some("canceling") => "cancelling",
        _ => "in_progress",
    };
    Look {
        status: status.into(),
        request_counts: Some(counts(processing + succeeded + failed, succeeded, failed)),
        errors: None,
        raw,
    }
}

async fn anthropic_results(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    id: &str,
    custom_ids: &[String],
) -> Result<Results, LvError> {
    // Read from the deployment's own address rather than the `results_url` the batch names, so
    // the key goes nowhere else.
    let (url, headers) = adapter.anthropic_endpoint(target, &format!("messages/batches/{id}/results"))?;
    let bytes = send(client, adapter, target, reqwest::Method::GET, &url, &headers, None).await?;
    let mut lines = Vec::new();
    for line in String::from_utf8_lossy(&bytes).lines().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(line).map_err(|_| unreadable(target, "results"))?;
        let Some(n) = v["custom_id"].as_str().and_then(place_of) else { continue };
        let Some(custom_id) = custom_ids.get(n) else { continue };
        let result = &v["result"];
        let line = match result["type"].as_str() {
            Some("succeeded") => match anthropic::parse_response(&result["message"]) {
                Ok(out) => success_line(custom_id, n, openai_chat::encode_response(&out)),
                Err(e) => failure_line(custom_id, n, 502, "invalid_response", &e.message),
            },
            Some("errored") => {
                let e = result.pointer("/error/error").unwrap_or(&result["error"]);
                let code = e["type"].as_str().unwrap_or("api_error");
                let status = if code == "invalid_request_error" { 400 } else { 500 };
                failure_line(custom_id, n, status, code, e["message"].as_str().unwrap_or("the request failed"))
            }
            Some("canceled") => failure_line(custom_id, n, 499, "batch_cancelled", "the batch was cancelled first"),
            _ => failure_line(custom_id, n, 408, "batch_expired", "the batch expired first"),
        };
        lines.push((n, line));
    }
    Ok(split(lines))
}

// ---------------------------------------------------------------------------------------------
// Bedrock batch inference
// ---------------------------------------------------------------------------------------------

/// Where Bedrock's files go: the bucket and the prefix within it.
struct S3Place {
    bucket: String,
    prefix: String,
}

fn s3_place(target: &Target) -> Result<S3Place, LvError> {
    let uri = target.credential("batch_s3_uri").ok_or_else(|| {
        LvError::bad_request(
            "bedrock batches need `credentials.batch_s3_uri` (s3://bucket/prefix) and `credentials.batch_role_arn`",
        )
        .with_provider("bedrock")
    })?;
    let rest = uri
        .strip_prefix("s3://")
        .ok_or_else(|| LvError::bad_request("`credentials.batch_s3_uri` starts with s3://").with_provider("bedrock"))?;
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    Ok(S3Place { bucket: bucket.to_string(), prefix: prefix.trim_matches('/').to_string() })
}

fn s3_key(place: &S3Place, rest: &str) -> String {
    if place.prefix.is_empty() { rest.to_string() } else { format!("{}/{rest}", place.prefix) }
}

/// A signed S3 request for `key` in `bucket`. `credentials.batch_s3_endpoint` names another
/// S3-compatible address, reached by path.
fn s3_request(
    target: &Target,
    method: &str,
    bucket: &str,
    key: &str,
    body: &[u8],
) -> Result<(String, Vec<(String, String)>), LvError> {
    let region = bedrock::region(target)?;
    let creds = crate::auth::static_aws_credentials(target).ok_or_else(|| {
        LvError::new(
            ErrorKind::Authentication,
            "bedrock batches need AWS credentials to reach S3, not only a Bedrock API key",
        )
        .with_provider("bedrock")
    })?;
    let key = sigv4::uri_encode(key, true);
    let (base, path) = match target.credential("batch_s3_endpoint") {
        Some(endpoint) => {
            let endpoint = endpoint.trim_end_matches('/').to_string();
            let prefix = endpoint
                .split("://")
                .nth(1)
                .and_then(|r| r.find('/').map(|at| r[at..].to_string()))
                .unwrap_or_default();
            (endpoint, format!("{prefix}/{bucket}/{key}"))
        }
        None => (format!("https://{bucket}.s3.{region}.amazonaws.com"), format!("/{key}")),
    };
    let host = base.split("://").nth(1).unwrap_or(&base).split('/').next().unwrap_or_default().to_string();
    let headers = sigv4::sign_s3(method, &host, &path, "", body, &creds, &region, SystemTime::now());
    let origin = base.split("://").next().map(|s| format!("{s}://{host}")).unwrap_or_default();
    Ok((format!("{origin}{path}"), headers))
}

/// A signed request to Bedrock's control plane, where jobs are made. `credentials.bedrock_control_base`
/// names another address for it.
fn bedrock_control(
    target: &Target,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<(String, Vec<(String, String)>), LvError> {
    let region = bedrock::region(target)?;
    let mut control = target.clone();
    control.api_base = target.credential("bedrock_control_base");
    // Jobs are made with AWS credentials; a Bedrock API key does not reach S3.
    control.api_key = None;
    bedrock::signed_to(&control, &format!("https://bedrock.{region}.amazonaws.com"), method, path, body)
}

fn bedrock_model_input(target: &Target, line: &Value) -> Result<Value, LvError> {
    if !target.model.contains("anthropic.") {
        return Err(LvError::new(
            ErrorKind::UnsupportedParams,
            format!("bedrock batches here take Anthropic models, and `{}` is not one", target.model),
        )
        .with_provider("bedrock"));
    }
    let mut report = TransformReport::default();
    let mut body = anthropic::encode_request(&conversation(line)?, &target.model, &mut report);
    if let Value::Object(o) = &mut body {
        o.remove("model");
        o.remove("stream");
        o.insert("anthropic_version".into(), "bedrock-2023-05-31".into());
    }
    Ok(body)
}

async fn bedrock_submit(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    lines: &[Value],
) -> Result<Started, LvError> {
    chat_only(lines, target)?;
    let place = s3_place(target)?;
    let role = target.credential("batch_role_arn").ok_or_else(|| {
        LvError::bad_request(
            "bedrock batches need `credentials.batch_role_arn`, the role Bedrock reads and writes S3 as",
        )
        .with_provider("bedrock")
    })?;
    let mut file = Vec::new();
    for (n, line) in lines.iter().enumerate() {
        let record = json!({"recordId": our_id(n), "modelInput": bedrock_model_input(target, line)?});
        file.extend(serde_json::to_vec(&record).unwrap_or_default());
        file.push(b'\n');
    }
    let job = format!("llmvega-{:x}", nanos());
    let input_key = s3_key(&place, &format!("{job}/input.jsonl"));
    let (url, headers) = s3_request(target, "PUT", &place.bucket, &input_key, &file)?;
    send(client, adapter, target, reqwest::Method::PUT, &url, &headers, Some((file, "application/jsonl"))).await?;
    let input = format!("s3://{}/{input_key}", place.bucket);
    let output = format!("s3://{}/{}/", place.bucket, s3_key(&place, &format!("{job}/output")));
    let create = json!({
        "jobName": job, "roleArn": role, "modelId": target.model,
        "inputDataConfig": {"s3InputDataConfig": {"s3Uri": input, "s3InputFormat": "JSONL"}},
        "outputDataConfig": {"s3OutputDataConfig": {"s3Uri": output}},
    });
    let body = serde_json::to_vec(&create).unwrap_or_default();
    let (url, headers) = bedrock_control(target, "POST", "model-invocation-job", &body)?;
    let raw = json_of(
        &send(client, adapter, target, reqwest::Method::POST, &url, &headers, Some((body, "application/json"))).await?,
        target,
        "job",
    )?;
    let arn = raw.get("jobArn").and_then(Value::as_str).ok_or_else(|| unreadable(target, "job"))?;
    Ok(Started { id: arn.to_string(), input, status: "validating".into() })
}

fn bedrock_look(raw: Value) -> Look {
    let status = match raw.get("status").and_then(Value::as_str).unwrap_or_default() {
        "InProgress" => "in_progress",
        "Completed" | "PartiallyCompleted" => "completed",
        "Failed" => "failed",
        "Stopping" => "cancelling",
        "Stopped" => "cancelled",
        "Expired" => "expired",
        _ => "validating",
    };
    let errors = raw
        .get("message")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty() && status == "failed")
        .map(|m| json!({"object": "list", "data": [{"code": "job_failed", "message": m}]}));
    Look { status: status.into(), request_counts: None, errors, raw }
}

async fn bedrock_results(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    id: &str,
    raw: &Value,
    custom_ids: &[String],
) -> Result<Results, LvError> {
    // Bedrock writes `<output>/<job id>/<input file name>.out`.
    let output = raw.pointer("/outputDataConfig/s3OutputDataConfig/s3Uri").and_then(Value::as_str).unwrap_or_default();
    let Some(rest) = output.strip_prefix("s3://") else { return Ok(Results::default()) };
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    let job_id = id.rsplit('/').next().unwrap_or(id);
    let input = raw.pointer("/inputDataConfig/s3InputDataConfig/s3Uri").and_then(Value::as_str).unwrap_or_default();
    let name = input.rsplit('/').next().unwrap_or("input.jsonl");
    let key = format!(
        "{}{job_id}/{name}.out",
        if prefix.is_empty() || prefix.ends_with('/') { prefix.to_string() } else { format!("{prefix}/") }
    );
    let (url, headers) = s3_request(target, "GET", bucket, &key, b"")?;
    let bytes = send(client, adapter, target, reqwest::Method::GET, &url, &headers, None).await?;
    let mut lines = Vec::new();
    for line in String::from_utf8_lossy(&bytes).lines().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(line).map_err(|_| unreadable(target, "results"))?;
        let Some(n) = v["recordId"].as_str().and_then(place_of) else { continue };
        let Some(custom_id) = custom_ids.get(n) else { continue };
        let line = match v.get("modelOutput").filter(|o| !o.is_null()) {
            Some(out) => match anthropic::parse_response(out) {
                Ok(out) => success_line(custom_id, n, openai_chat::encode_response(&out)),
                Err(e) => failure_line(custom_id, n, 502, "invalid_response", &e.message),
            },
            None => {
                let code = v.pointer("/error/errorCode").map(|c| c.to_string().trim_matches('"').to_string());
                let status = code.as_deref().and_then(|c| c.parse().ok()).unwrap_or(500);
                let message = v.pointer("/error/errorMessage").and_then(Value::as_str).unwrap_or("the request failed");
                failure_line(custom_id, n, status, "bedrock_error", message)
            }
        };
        lines.push((n, line));
    }
    Ok(split(lines))
}

// ---------------------------------------------------------------------------------------------
// Vertex AI batch prediction
// ---------------------------------------------------------------------------------------------

/// The label each request carries, which Vertex echoes back with its result.
const LABEL: &str = "lv_request";

fn gcs_place(target: &Target) -> Result<(String, String), LvError> {
    let uri = target.credential("batch_gcs_uri").ok_or_else(|| {
        LvError::bad_request("vertex_ai batches need `credentials.batch_gcs_uri` (gs://bucket/prefix)")
            .with_provider("vertex_ai")
    })?;
    let rest = uri.strip_prefix("gs://").ok_or_else(|| {
        LvError::bad_request("`credentials.batch_gcs_uri` starts with gs://").with_provider("vertex_ai")
    })?;
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    Ok((bucket.to_string(), prefix.trim_matches('/').to_string()))
}

/// Cloud Storage's address: `credentials.gcs_base`, or Google's.
fn gcs_base(target: &Target) -> String {
    target
        .credential("gcs_base")
        .unwrap_or_else(|| "https://storage.googleapis.com".into())
        .trim_end_matches('/')
        .to_string()
}

fn gcs_headers(adapter: &dyn ProviderAdapter, target: &Target) -> Result<Vec<(String, String)>, LvError> {
    // The deployment's bearer token, as its own calls carry it.
    Ok(adapter.pass_through(target, "GET", "", b"")?.1)
}

async fn vertex_submit(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    lines: &[Value],
) -> Result<Started, LvError> {
    chat_only(lines, target)?;
    if target.model.starts_with("claude") {
        return Err(LvError::new(ErrorKind::UnsupportedParams, "vertex_ai batches here take Gemini models")
            .with_provider("vertex_ai"));
    }
    let (bucket, prefix) = gcs_place(target)?;
    let mut file = Vec::new();
    for (n, line) in lines.iter().enumerate() {
        let mut report = TransformReport::default();
        let mut request = gemini::encode_request(&conversation(line)?, "vertex_ai", &mut report);
        request["labels"] = json!({LABEL: our_id(n)});
        file.extend(serde_json::to_vec(&json!({"request": request})).unwrap_or_default());
        file.push(b'\n');
    }
    let job = format!("llmvega-{:x}", nanos());
    let key = if prefix.is_empty() { format!("{job}/input.jsonl") } else { format!("{prefix}/{job}/input.jsonl") };
    let url = format!(
        "{}/upload/storage/v1/b/{bucket}/o?uploadType=media&name={}",
        gcs_base(target),
        sigv4::uri_encode(&key, false)
    );
    send(
        client,
        adapter,
        target,
        reqwest::Method::POST,
        &url,
        &gcs_headers(adapter, target)?,
        Some((file, "application/jsonl")),
    )
    .await?;
    let input = format!("gs://{bucket}/{key}");
    let output = format!("gs://{bucket}/{}", key.trim_end_matches("input.jsonl").to_string() + "output");
    let project = VertexAdapter::project(target)?;
    let (location, _) = VertexAdapter::base(target);
    let create = json!({
        "displayName": job,
        "model": format!("publishers/google/models/{}", target.model),
        "inputConfig": {"instancesFormat": "jsonl", "gcsSource": {"uris": [input]}},
        "outputConfig": {"predictionsFormat": "jsonl", "gcsDestination": {"outputUriPrefix": output}},
    });
    let body = serde_json::to_vec(&create).unwrap_or_default();
    let path = format!("v1/projects/{project}/locations/{location}/batchPredictionJobs");
    let (url, headers) = adapter.pass_through(target, "POST", &path, &body)?;
    let raw = json_of(
        &send(client, adapter, target, reqwest::Method::POST, &url, &headers, Some((body, "application/json"))).await?,
        target,
        "job",
    )?;
    let name = raw.get("name").and_then(Value::as_str).ok_or_else(|| unreadable(target, "job"))?;
    Ok(Started { id: name.to_string(), input, status: vertex_look(raw.clone()).status })
}

fn vertex_look(raw: Value) -> Look {
    let status = match raw.get("state").and_then(Value::as_str).unwrap_or_default() {
        "JOB_STATE_RUNNING" | "JOB_STATE_UPDATING" | "JOB_STATE_PAUSED" => "in_progress",
        "JOB_STATE_SUCCEEDED" | "JOB_STATE_PARTIALLY_SUCCEEDED" => "completed",
        "JOB_STATE_FAILED" => "failed",
        "JOB_STATE_CANCELLING" => "cancelling",
        "JOB_STATE_CANCELLED" => "cancelled",
        "JOB_STATE_EXPIRED" => "expired",
        _ => "validating",
    };
    let request_counts = raw.get("completionStats").map(|s| {
        let n = |k: &str| s.get(k).and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok())).unwrap_or(0);
        let (ok, failed) = (n("successfulCount"), n("failedCount"));
        counts(ok + failed + n("incompleteCount"), ok, failed)
    });
    let errors = raw
        .pointer("/error/message")
        .and_then(Value::as_str)
        .map(|m| json!({"object": "list", "data": [{"code": "job_failed", "message": m}]}));
    Look { status: status.into(), request_counts, errors, raw }
}

async fn vertex_results(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    raw: &Value,
    custom_ids: &[String],
) -> Result<Results, LvError> {
    let Some(dir) = raw.pointer("/outputInfo/gcsOutputDirectory").and_then(Value::as_str) else {
        return Ok(Results::default());
    };
    let Some(rest) = dir.strip_prefix("gs://") else { return Ok(Results::default()) };
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    let headers = gcs_headers(adapter, target)?;
    let base = gcs_base(target);
    let list = format!("{base}/storage/v1/b/{bucket}/o?prefix={}", sigv4::uri_encode(prefix, false));
    let listed =
        json_of(&send(client, adapter, target, reqwest::Method::GET, &list, &headers, None).await?, target, "listing")?;
    let names: Vec<&str> = listed["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["name"].as_str())
        .filter(|n| n.ends_with(".jsonl"))
        .collect();
    let mut lines = Vec::new();
    for name in names {
        let url = format!("{base}/storage/v1/b/{bucket}/o/{}?alt=media", sigv4::uri_encode(name, false));
        let bytes = send(client, adapter, target, reqwest::Method::GET, &url, &headers, None).await?;
        for line in String::from_utf8_lossy(&bytes).lines().filter(|l| !l.trim().is_empty()) {
            let v: Value = serde_json::from_str(line).map_err(|_| unreadable(target, "results"))?;
            let Some(n) = v.pointer(&format!("/request/labels/{LABEL}")).and_then(Value::as_str).and_then(place_of)
            else {
                continue;
            };
            let Some(custom_id) = custom_ids.get(n) else { continue };
            let status = v["status"].as_str().unwrap_or_default();
            let line = match v.get("response").filter(|r| !r.is_null() && status.is_empty()) {
                Some(resp) => match gemini::parse_response(resp, &target.model, "vertex_ai") {
                    Ok(out) => success_line(custom_id, n, openai_chat::encode_response(&out)),
                    Err(e) => failure_line(custom_id, n, 502, "invalid_response", &e.message),
                },
                None => failure_line(
                    custom_id,
                    n,
                    500,
                    "vertex_error",
                    if status.is_empty() { "the request failed" } else { status },
                ),
            };
            lines.push((n, line));
        }
    }
    Ok(split(lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_states_read_as_openai_ones() {
        let l = anthropic_look(
            json!({"processing_status": "in_progress", "request_counts": {"processing": 2, "succeeded": 1, "errored": 0, "canceled": 0, "expired": 0}}),
        );
        assert_eq!((l.status.as_str(), l.request_counts.unwrap()), ("in_progress", counts(3, 1, 0)));
        let l = anthropic_look(
            json!({"processing_status": "ended", "cancel_initiated_at": "2026-11-21T00:00:00Z", "request_counts": {"succeeded": 1, "canceled": 2}}),
        );
        assert_eq!((l.status.as_str(), l.request_counts.unwrap()), ("cancelled", counts(3, 1, 2)));
        assert_eq!(anthropic_look(json!({"processing_status": "ended"})).status, "completed");
    }

    #[test]
    fn cloud_job_states_read_as_openai_ones() {
        for (state, want) in [
            ("Submitted", "validating"),
            ("InProgress", "in_progress"),
            ("PartiallyCompleted", "completed"),
            ("Stopped", "cancelled"),
            ("Expired", "expired"),
        ] {
            assert_eq!(bedrock_look(json!({"status": state})).status, want, "{state}");
        }
        let failed = bedrock_look(json!({"status": "Failed", "message": "no access to the bucket"}));
        assert_eq!(failed.errors.unwrap()["data"][0]["message"], "no access to the bucket");
        let v = vertex_look(
            json!({"state": "JOB_STATE_SUCCEEDED", "completionStats": {"successfulCount": "3", "failedCount": "1"}}),
        );
        assert_eq!((v.status.as_str(), v.request_counts.unwrap()), ("completed", counts(4, 3, 1)));
        assert_eq!(vertex_look(json!({"state": "JOB_STATE_PENDING"})).status, "validating");
    }

    #[test]
    fn results_are_split_and_put_back_in_order() {
        let r = split(vec![
            (2, failure_line("c", 2, 400, "x", "bad")),
            (1, success_line("b", 1, json!({}))),
            (0, success_line("a", 0, json!({}))),
        ]);
        let out = String::from_utf8(r.output.unwrap().to_vec()).unwrap();
        let ids: Vec<String> = out
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["custom_id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(r.errors.unwrap().iter().filter(|b| **b == b'\n').count(), 1);
        assert_eq!(place_of("lv-12"), Some(12));
        assert_eq!(place_of("other"), None);
    }
}
