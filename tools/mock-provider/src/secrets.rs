//! Mock secret managers: HashiCorp Vault (key/value versions 1 and 2, token, AppRole and
//! Kubernetes sign-in), AWS Secrets Manager, Google Secret Manager and Azure Key Vault (client
//! secret and managed identity sign-in).
//!
//! Secrets are kept in [`MockState`] under `vault:<mount>/<path>`, `aws:<name>`,
//! `google:<project>/<name>` and `azure:<name>`, each as its list of versions. What the tests
//! may present:
//!
//! - Vault: token `mock-root`, AppRole `mock-role` / `mock-secret-id`, Kubernetes role
//!   `mock-role` with JWT `mock-jwt`. Tokens from signing in stop working after
//!   [`MockState::revoke_vault_logins`].
//! - AWS: requests signed with key id `MOCKAKID` for `secretsmanager` (the signature itself is
//!   checked by the tests, from the recorded request).
//! - Google: bearer `mock-google-token`.
//! - Azure: client `mock-client` / `mock-secret` at `/kv-login/<tenant>/oauth2/v2.0/token`, or the
//!   managed identity at `/metadata/identity/oauth2/token`; tokens are for `https://vault.azure.net`.
//! - Google Cloud KMS (bearer `mock-google-token`) and AWS KMS (signed for `kms`): a ciphertext is
//!   the bytes `mock-wrapped:` followed by the plaintext, for key `MOCK_KMS_KEY` only.
//! - Conjur: account `mock`, login `host/llmvega`, API key `mock-api-key`; secrets under
//!   `conjur:<id>`. Tokens issued stop working after [`MockState::revoke_vault_logins`].
//! - Custom: header `x-api-key: mock-custom`; secrets under `custom:<name>`.

use std::{
    collections::HashMap,
    sync::{Arc, atomic::Ordering},
};

use axum::{
    Json,
    extract::{Form, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use bytes::Bytes;
use serde_json::{Value, json};

use crate::MockState;

impl MockState {
    /// Adds a version of a secret.
    pub fn put_secret(&self, key: &str, value: impl Into<String>) {
        self.secrets.lock().unwrap().entry(key.to_string()).or_default().push(value.into());
    }

    /// Every version of a secret, oldest first.
    pub fn secret_versions(&self, key: &str) -> Vec<String> {
        self.secrets.lock().unwrap().get(key).cloned().unwrap_or_default()
    }

    /// Removes a secret and all its versions.
    pub fn delete_secret(&self, key: &str) {
        self.secrets.lock().unwrap().remove(key);
    }

    /// Tokens Vault issued at sign-in stop working, as if revoked.
    pub fn revoke_vault_logins(&self) {
        self.vault_logins.lock().unwrap().clear();
    }
}

fn error(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(body)).into_response()
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Vault
// ---------------------------------------------------------------------------------------------

pub(crate) async fn vault_login(
    State(state): State<Arc<MockState>>,
    Path(mount): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record(&format!("/vault/login/{mount}"), &headers, &json!({}));
    let accepted = match mount.as_str() {
        "approle" => body["role_id"] == "mock-role" && body["secret_id"] == "mock-secret-id",
        "kubernetes" => body["role"] == "mock-role" && body["jwt"] == "mock-jwt",
        _ => false,
    };
    if !accepted {
        return error(400, json!({"errors": ["invalid role or secret ID"]}));
    }
    let n = state.tokens_issued.fetch_add(1, Ordering::SeqCst) + 1;
    let token = format!("s.mock-login-{n}");
    state.vault_logins.lock().unwrap().insert(token.clone());
    Json(json!({"auth": {"client_token": token, "lease_duration": 3600, "renewable": true}})).into_response()
}

fn vault_allowed(state: &MockState, headers: &HeaderMap) -> bool {
    let token = header(headers, "x-vault-token");
    token == "mock-root" || state.vault_logins.lock().unwrap().contains(token)
}

#[derive(serde::Deserialize)]
pub(crate) struct VaultQuery {
    version: Option<usize>,
}

/// `GET /v1/<mount>/<path>`: `secret` is a version 2 engine (`secret/data/<path>`), `kv1` a
/// version 1 one.
pub(crate) async fn vault_read(
    State(state): State<Arc<MockState>>,
    Path((mount, path)): Path<(String, String)>,
    Query(q): Query<VaultQuery>,
    headers: HeaderMap,
) -> Response {
    state.record(&format!("/vault/read/{mount}/{path}"), &headers, &json!({}));
    if !vault_allowed(&state, &headers) {
        return error(403, json!({"errors": ["permission denied"]}));
    }
    let (v2, name) = match (mount.as_str(), path.strip_prefix("data/")) {
        ("secret", Some(name)) => (true, name),
        ("kv1", _) => (false, path.as_str()),
        _ => return error(404, json!({"errors": []})),
    };
    let versions = state.secret_versions(&format!("vault:{mount}/{name}"));
    let n = q.version.unwrap_or(versions.len());
    let Some(fields) = n.checked_sub(1).and_then(|i| versions.get(i)) else {
        return error(404, json!({"errors": []}));
    };
    let fields: Value = serde_json::from_str(fields).unwrap_or(Value::Null);
    if v2 {
        Json(json!({"data": {"data": fields, "metadata": {"version": n}}})).into_response()
    } else {
        Json(json!({"data": fields})).into_response()
    }
}

pub(crate) async fn vault_write(
    State(state): State<Arc<MockState>>,
    Path((mount, path)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record(&format!("/vault/write/{mount}/{path}"), &headers, &json!({}));
    if !vault_allowed(&state, &headers) {
        return error(403, json!({"errors": ["permission denied"]}));
    }
    let (fields, name) = match (mount.as_str(), path.strip_prefix("data/")) {
        ("secret", Some(name)) => (body["data"].clone(), name.to_string()),
        ("kv1", _) => (body, path.clone()),
        _ => return error(404, json!({"errors": []})),
    };
    if !fields.is_object() {
        return error(400, json!({"errors": ["no data provided"]}));
    }
    let key = format!("vault:{mount}/{name}");
    state.put_secret(&key, fields.to_string());
    Json(json!({"data": {"version": state.secret_versions(&key).len()}})).into_response()
}

// ---------------------------------------------------------------------------------------------
// AWS Secrets Manager
// ---------------------------------------------------------------------------------------------

fn aws_version_id(n: usize) -> String {
    format!("00000000-0000-0000-0000-{n:012}")
}

fn aws_error(kind: &str, message: &str) -> Response {
    error(400, json!({"__type": kind, "message": message}))
}

pub(crate) async fn aws_secrets(State(state): State<Arc<MockState>>, headers: HeaderMap, body: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.record("/aws/secretsmanager", &headers, &body);
    let auth = header(&headers, "authorization");
    if !auth.starts_with("AWS4-HMAC-SHA256 Credential=MOCKAKID/") || !auth.contains("/secretsmanager/aws4_request") {
        return error(
            400,
            json!({"__type": "UnrecognizedClientException", "message": "The security token included in the request is invalid."}),
        );
    }
    let action = header(&headers, "x-amz-target").strip_prefix("secretsmanager.").unwrap_or_default().to_string();
    match action.as_str() {
        "GetSecretValue" => {
            let name = body["SecretId"].as_str().unwrap_or_default();
            let versions = state.secret_versions(&format!("aws:{name}"));
            let index = match (body["VersionId"].as_str(), body["VersionStage"].as_str()) {
                (Some(id), _) => (1..=versions.len()).find(|n| aws_version_id(*n) == id),
                (None, Some("AWSPREVIOUS")) => versions.len().checked_sub(1).filter(|n| *n > 0),
                (None, Some("AWSCURRENT") | None) => Some(versions.len()).filter(|n| *n > 0),
                (None, Some(_)) => None,
            };
            match index {
                Some(n) => Json(json!({
                    "Name": name,
                    "SecretString": versions[n - 1],
                    "VersionId": aws_version_id(n),
                }))
                .into_response(),
                None => aws_error("ResourceNotFoundException", "Secrets Manager can't find the specified secret."),
            }
        }
        "PutSecretValue" => {
            let name = body["SecretId"].as_str().unwrap_or_default();
            let key = format!("aws:{name}");
            if state.secret_versions(&key).is_empty() {
                return aws_error("ResourceNotFoundException", "Secrets Manager can't find the specified secret.");
            }
            state.put_secret(&key, body["SecretString"].as_str().unwrap_or_default());
            Json(json!({"Name": name, "VersionId": aws_version_id(state.secret_versions(&key).len())})).into_response()
        }
        "CreateSecret" => {
            let name = body["Name"].as_str().unwrap_or_default();
            let key = format!("aws:{name}");
            if !state.secret_versions(&key).is_empty() {
                return aws_error("ResourceExistsException", "the secret already exists");
            }
            state.put_secret(&key, body["SecretString"].as_str().unwrap_or_default());
            Json(json!({"Name": name, "VersionId": aws_version_id(1)})).into_response()
        }
        _ => aws_error("InvalidAction", "unknown action"),
    }
}

// ---------------------------------------------------------------------------------------------
// Google Secret Manager
// ---------------------------------------------------------------------------------------------

fn google_allowed(headers: &HeaderMap) -> bool {
    header(headers, "authorization") == "Bearer mock-google-token"
}

fn google_error(status: u16, message: &str) -> Response {
    error(status, json!({"error": {"code": status, "message": message}}))
}

/// `GET /v1/projects/<project>/secrets/<secret>/versions/<version>:access`.
pub(crate) async fn google_access(
    State(state): State<Arc<MockState>>,
    Path((project, secret, version)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    state.record(&format!("/google/{project}/{secret}/{version}"), &headers, &json!({}));
    if !google_allowed(&headers) {
        return google_error(401, "Request had invalid authentication credentials.");
    }
    let Some(version) = version.strip_suffix(":access") else {
        return google_error(404, "no such method");
    };
    let versions = state.secret_versions(&format!("google:{project}/{secret}"));
    let n = if version == "latest" { versions.len() } else { version.parse().unwrap_or(0) };
    let Some(value) = n.checked_sub(1).and_then(|i| versions.get(i)) else {
        return google_error(
            404,
            &format!("Secret [projects/{project}/secrets/{secret}] not found or has no versions."),
        );
    };
    let data = base64::engine::general_purpose::STANDARD.encode(value);
    Json(json!({
        "name": format!("projects/{project}/secrets/{secret}/versions/{n}"),
        "payload": {"data": data},
    }))
    .into_response()
}

/// `POST /v1/projects/<project>/secrets/<secret>:addVersion`.
pub(crate) async fn google_add_version(
    State(state): State<Arc<MockState>>,
    Path((project, secret_action)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record(&format!("/google/{project}/{secret_action}"), &headers, &json!({}));
    if !google_allowed(&headers) {
        return google_error(401, "Request had invalid authentication credentials.");
    }
    let Some(secret) = secret_action.strip_suffix(":addVersion") else {
        return google_error(404, "no such method");
    };
    let key = format!("google:{project}/{secret}");
    if !state.secrets.lock().unwrap().contains_key(&key) {
        return google_error(404, &format!("Secret [projects/{project}/secrets/{secret}] not found."));
    }
    let data = body["payload"]["data"].as_str().unwrap_or_default();
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
        return google_error(400, "payload.data is not base64");
    };
    state.put_secret(&key, String::from_utf8_lossy(&bytes));
    let n = state.secret_versions(&key).len();
    Json(json!({"name": format!("projects/{project}/secrets/{secret}/versions/{n}"), "state": "ENABLED"}))
        .into_response()
}

#[derive(serde::Deserialize)]
pub(crate) struct CreateQuery {
    #[serde(rename = "secretId")]
    secret_id: String,
}

/// `POST /v1/projects/<project>/secrets?secretId=<secret>`: a secret with no versions yet.
pub(crate) async fn google_create(
    State(state): State<Arc<MockState>>,
    Path(project): Path<String>,
    Query(q): Query<CreateQuery>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record(&format!("/google/{project}/create/{}", q.secret_id), &headers, &body);
    if !google_allowed(&headers) {
        return google_error(401, "Request had invalid authentication credentials.");
    }
    if body["replication"].is_null() {
        return google_error(400, "replication is required");
    }
    let key = format!("google:{project}/{}", q.secret_id);
    let mut secrets = state.secrets.lock().unwrap();
    if secrets.contains_key(&key) {
        return google_error(409, "Secret already exists.");
    }
    secrets.insert(key, Vec::new());
    Json(json!({"name": format!("projects/{project}/secrets/{}", q.secret_id)})).into_response()
}

// ---------------------------------------------------------------------------------------------
// Azure Key Vault
// ---------------------------------------------------------------------------------------------

const KV_RESOURCE: &str = "https://vault.azure.net";

pub(crate) async fn kv_login(
    State(state): State<Arc<MockState>>,
    Path(tenant): Path<String>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    state.record(&format!("/kv-login/{tenant}"), &headers, &json!({"scope": form.get("scope")}));
    let get = |k: &str| form.get(k).map(String::as_str);
    if get("grant_type") != Some("client_credentials")
        || get("client_id") != Some("mock-client")
        || get("client_secret") != Some("mock-secret")
    {
        return error(
            401,
            json!({"error": "invalid_client", "error_description": "AADSTS7000215: Invalid client secret provided."}),
        );
    }
    if get("scope") != Some(&format!("{KV_RESOURCE}/.default")) {
        return error(400, json!({"error": "invalid_scope", "error_description": "wrong scope"}));
    }
    state.tokens_issued.fetch_add(1, Ordering::SeqCst);
    Json(json!({"token_type": "Bearer", "expires_in": 3599, "access_token": "mock-kv-token"})).into_response()
}

#[derive(serde::Deserialize)]
pub(crate) struct ImdsQuery {
    resource: String,
}

/// The instance metadata service's managed identity token.
pub(crate) async fn kv_managed_identity(
    State(state): State<Arc<MockState>>,
    Query(q): Query<ImdsQuery>,
    headers: HeaderMap,
) -> Response {
    state.record("/kv-imds", &headers, &json!({"resource": q.resource}));
    if header(&headers, "metadata") != "true" {
        return error(
            400,
            json!({"error": "invalid_request", "error_description": "Required metadata header not specified"}),
        );
    }
    if q.resource != KV_RESOURCE {
        return error(400, json!({"error": "invalid_resource"}));
    }
    state.tokens_issued.fetch_add(1, Ordering::SeqCst);
    // The identity endpoints give seconds as text.
    Json(json!({"token_type": "Bearer", "expires_in": "3599", "access_token": "mock-kv-mi-token"})).into_response()
}

#[derive(serde::Deserialize)]
pub(crate) struct KvQuery {
    #[serde(rename = "api-version")]
    api_version: Option<String>,
}

fn kv_allowed(headers: &HeaderMap) -> bool {
    matches!(header(headers, "authorization"), "Bearer mock-kv-token" | "Bearer mock-kv-mi-token")
}

fn kv_error(status: u16, code: &str, message: &str) -> Response {
    error(status, json!({"error": {"code": code, "message": message}}))
}

async fn kv_get(state: &MockState, name: &str, version: Option<&str>, q: &KvQuery, headers: &HeaderMap) -> Response {
    state.record(&format!("/kv/{name}/{}", version.unwrap_or("")), headers, &json!({}));
    if q.api_version.as_deref() != Some("7.4") {
        return kv_error(400, "BadParameter", "api-version is required");
    }
    if !kv_allowed(headers) {
        return kv_error(401, "Unauthorized", "AKV10000: Request is missing a Bearer or PoP token.");
    }
    let versions = state.secret_versions(&format!("azure:{name}"));
    let n = match version {
        Some(v) => v.strip_prefix('v').and_then(|n| n.parse().ok()).unwrap_or(0),
        None => versions.len(),
    };
    match n.checked_sub(1).and_then(|i| versions.get(i)) {
        Some(value) => Json(json!({"value": value, "id": format!("https://mock.vault.azure.net/secrets/{name}/v{n}")}))
            .into_response(),
        None => {
            kv_error(404, "SecretNotFound", &format!("A secret with (name/id) {name} was not found in this key vault."))
        }
    }
}

pub(crate) async fn kv_latest(
    State(state): State<Arc<MockState>>,
    Path(name): Path<String>,
    Query(q): Query<KvQuery>,
    headers: HeaderMap,
) -> Response {
    kv_get(&state, &name, None, &q, &headers).await
}

pub(crate) async fn kv_version(
    State(state): State<Arc<MockState>>,
    Path((name, version)): Path<(String, String)>,
    Query(q): Query<KvQuery>,
    headers: HeaderMap,
) -> Response {
    kv_get(&state, &name, Some(&version), &q, &headers).await
}

pub(crate) async fn kv_set(
    State(state): State<Arc<MockState>>,
    Path(name): Path<String>,
    Query(q): Query<KvQuery>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record(&format!("/kv/{name}/set"), &headers, &json!({}));
    if q.api_version.as_deref() != Some("7.4") {
        return kv_error(400, "BadParameter", "api-version is required");
    }
    if !kv_allowed(&headers) {
        return kv_error(401, "Unauthorized", "AKV10000: Request is missing a Bearer or PoP token.");
    }
    let Some(value) = body["value"].as_str() else {
        return kv_error(400, "BadParameter", "value is required");
    };
    let key = format!("azure:{name}");
    state.put_secret(&key, value);
    let n = state.secret_versions(&key).len();
    Json(json!({"value": value, "id": format!("https://mock.vault.azure.net/secrets/{name}/v{n}")})).into_response()
}

// ---------------------------------------------------------------------------------------------
// Key management services
// ---------------------------------------------------------------------------------------------

/// The key the mock KMSes decrypt with.
pub const MOCK_KMS_KEY: &str = "projects/p/locations/global/keyRings/r/cryptoKeys/k";

/// What a mock KMS would have made of `plaintext`, as base64.
pub fn mock_wrap(plaintext: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(format!("mock-wrapped:{plaintext}"))
}

fn mock_unwrap(ciphertext: &str) -> Option<String> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(ciphertext).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    text.strip_prefix("mock-wrapped:").map(|p| base64::engine::general_purpose::STANDARD.encode(p))
}

/// `POST /v1/<key>:decrypt`.
pub(crate) async fn google_kms_decrypt(
    State(state): State<Arc<MockState>>,
    Path(key): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record(&format!("/gkms/{key}"), &headers, &body);
    if !google_allowed(&headers) {
        return google_error(401, "Request had invalid authentication credentials.");
    }
    if key != format!("{MOCK_KMS_KEY}:decrypt") {
        return google_error(404, "no such key");
    }
    match body["ciphertext"].as_str().and_then(mock_unwrap) {
        Some(plaintext) => Json(json!({"plaintext": plaintext})).into_response(),
        None => google_error(400, "Decryption failed: the ciphertext is invalid."),
    }
}

pub(crate) async fn aws_kms(State(state): State<Arc<MockState>>, headers: HeaderMap, body: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.record("/aws/kms", &headers, &body);
    let auth = header(&headers, "authorization");
    if !auth.starts_with("AWS4-HMAC-SHA256 Credential=MOCKAKID/") || !auth.contains("/kms/aws4_request") {
        return aws_error("UnrecognizedClientException", "The security token included in the request is invalid.");
    }
    if header(&headers, "x-amz-target") != "TrentService.Decrypt" {
        return aws_error("InvalidAction", "unknown action");
    }
    if body["KeyId"].as_str().is_some_and(|k| k != MOCK_KMS_KEY) {
        return aws_error(
            "IncorrectKeyException",
            "The key ID in the request does not identify the key that encrypted the ciphertext.",
        );
    }
    match body["CiphertextBlob"].as_str().and_then(mock_unwrap) {
        Some(plaintext) => Json(json!({"Plaintext": plaintext, "KeyId": MOCK_KMS_KEY})).into_response(),
        None => aws_error("InvalidCiphertextException", ""),
    }
}

// ---------------------------------------------------------------------------------------------
// CyberArk Conjur
// ---------------------------------------------------------------------------------------------

pub(crate) async fn conjur_login(
    State(state): State<Arc<MockState>>,
    Path((account, login)): Path<(String, String)>,
    headers: HeaderMap,
    body: String,
) -> Response {
    state.record(&format!("/conjur/login/{account}/{login}"), &headers, &json!({}));
    if account != "mock" || login != "host/llmvega" || body != "mock-api-key" {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let n = state.tokens_issued.fetch_add(1, Ordering::SeqCst) + 1;
    let token = format!("{{\"protected\":\"mock\",\"payload\":\"conjur-{n}\"}}");
    state.vault_logins.lock().unwrap().insert(base64::engine::general_purpose::STANDARD.encode(&token));
    if header(&headers, "accept-encoding") == "base64" {
        base64::engine::general_purpose::STANDARD.encode(token).into_response()
    } else {
        token.into_response()
    }
}

fn conjur_allowed(state: &MockState, headers: &HeaderMap) -> bool {
    let auth = header(headers, "authorization");
    auth.strip_prefix("Token token=\"")
        .and_then(|t| t.strip_suffix('"'))
        .is_some_and(|t| state.vault_logins.lock().unwrap().contains(t))
}

#[derive(serde::Deserialize)]
pub(crate) struct VersionQuery {
    version: Option<usize>,
}

pub(crate) async fn conjur_read(
    State(state): State<Arc<MockState>>,
    Path((account, id)): Path<(String, String)>,
    Query(q): Query<VersionQuery>,
    headers: HeaderMap,
) -> Response {
    state.record(&format!("/conjur/read/{account}/{id}"), &headers, &json!({}));
    if !conjur_allowed(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let versions = state.secret_versions(&format!("conjur:{id}"));
    let n = q.version.unwrap_or(versions.len());
    match n.checked_sub(1).and_then(|i| versions.get(i)) {
        Some(v) if account == "mock" => v.clone().into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

pub(crate) async fn conjur_write(
    State(state): State<Arc<MockState>>,
    Path((account, id)): Path<(String, String)>,
    headers: HeaderMap,
    body: String,
) -> Response {
    state.record(&format!("/conjur/write/{account}/{id}"), &headers, &json!({}));
    if !conjur_allowed(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    // Only variables declared in a policy, which the mock takes as those already holding a value.
    let key = format!("conjur:{id}");
    if account != "mock" || state.secret_versions(&key).is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    state.put_secret(&key, body);
    StatusCode::CREATED.into_response()
}

// ---------------------------------------------------------------------------------------------
// A secret store of one's own
// ---------------------------------------------------------------------------------------------

pub(crate) async fn custom_read(
    State(state): State<Arc<MockState>>,
    Path(name): Path<String>,
    Query(q): Query<VersionQuery>,
    headers: HeaderMap,
) -> Response {
    state.record(&format!("/custom/{name}"), &headers, &json!({}));
    if header(&headers, "x-api-key") != "mock-custom" {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let versions = state.secret_versions(&format!("custom:{name}"));
    let n = q.version.unwrap_or(versions.len());
    match n.checked_sub(1).and_then(|i| versions.get(i)) {
        Some(v) => Json(json!({"value": v})).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

pub(crate) async fn custom_write(
    State(state): State<Arc<MockState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record(&format!("/custom/{name}"), &headers, &body);
    if header(&headers, "x-api-key") != "mock-custom" {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    state.put_secret(&format!("custom:{name}"), body["value"].as_str().unwrap_or_default());
    StatusCode::NO_CONTENT.into_response()
}
