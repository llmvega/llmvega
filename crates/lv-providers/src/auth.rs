//! Credentials resolved at request time (OAuth access tokens, temporary cloud credentials),
//! cached until shortly before they expire.
//!
//! A [`CredentialSource`] returns extra entries for `Target::credentials`; the executor merges
//! them in before the adapter builds the request, so adapters stay synchronous.

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    pin::Pin,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use lv_types::{ErrorKind, LvError};
use serde_json::Value;

use crate::{
    Target,
    sigv4::{self, AwsCredentials},
};

pub type Resolved = BTreeMap<String, String>;
pub type ResolveFuture<'a> = Pin<Box<dyn Future<Output = Result<Resolved, LvError>> + Send + 'a>>;

/// Refresh this long before the reported expiry, so in-flight requests never carry a dead token.
const REFRESH_MARGIN: Duration = Duration::from_secs(60);

pub trait CredentialSource: Send + Sync {
    /// Credentials to add to `target`, or an empty map when nothing needs resolving.
    fn resolve<'a>(&'a self, client: &'a reqwest::Client, target: &'a Target) -> ResolveFuture<'a>;
}

#[derive(Default)]
pub struct TokenCache {
    entries: Mutex<HashMap<String, (Resolved, Instant)>>,
}

impl std::fmt::Debug for TokenCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenCache")
    }
}

impl TokenCache {
    pub async fn get_or_fetch<F, Fut>(&self, key: &str, fetch: F) -> Result<Resolved, LvError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(Resolved, Duration), LvError>>,
    {
        if let Some((v, expires)) = self.entries.lock().unwrap().get(key)
            && *expires > Instant::now() + REFRESH_MARGIN
        {
            return Ok(v.clone());
        }
        let (v, ttl) = fetch().await?;
        self.entries.lock().unwrap().insert(key.to_string(), (v.clone(), Instant::now() + ttl));
        Ok(v)
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn auth_error(provider: &str, msg: impl Into<String>) -> LvError {
    LvError::new(ErrorKind::Authentication, msg).with_provider(provider)
}

/// POSTs a form to a token endpoint and returns the JSON response.
async fn token_request(
    client: &reqwest::Client,
    provider: &str,
    url: &str,
    form: &[(&str, &str)],
) -> Result<Value, LvError> {
    let resp = client.post(url).form(form).timeout(Duration::from_secs(30)).send().await.map_err(|e| {
        LvError::new(ErrorKind::ApiConnection, format!("token request failed: {e}")).with_provider(provider)
    })?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let kind = if status.is_server_error() { ErrorKind::ServiceUnavailable } else { ErrorKind::Authentication };
        return Err(LvError::new(
            kind,
            format!("token endpoint returned {status}: {}", crate::errors::truncate(&body)),
        )
        .with_provider(provider));
    }
    serde_json::from_str(&body).map_err(|e| {
        LvError::new(ErrorKind::ApiConnection, format!("invalid token response: {e}")).with_provider(provider)
    })
}

fn expires_in(v: &Value) -> Duration {
    Duration::from_secs(
        v.get("expires_in").and_then(|e| e.as_u64().or_else(|| e.as_str()?.parse().ok())).unwrap_or(3600),
    )
}

// ---------------------------------------------------------------------------------------------
// Google (Vertex AI)
// ---------------------------------------------------------------------------------------------

/// Google OAuth for Vertex AI. Sources, in order: a static `credentials.access_token`; a
/// service-account or authorized-user JSON from `credentials.vertex_credentials` (inline JSON
/// or a file path) or `GOOGLE_APPLICATION_CREDENTIALS`.
#[derive(Debug, Default)]
pub struct GoogleCredentials {
    cache: TokenCache,
}

const GOOGLE_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const GOOGLE_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";

fn load_google_json(target: &Target) -> Result<Option<Value>, LvError> {
    let Some(src) = target.credential("vertex_credentials").or_else(|| env("GOOGLE_APPLICATION_CREDENTIALS")) else {
        return Ok(None);
    };
    let text = if src.trim_start().starts_with('{') {
        src
    } else {
        std::fs::read_to_string(&src)
            .map_err(|e| auth_error("vertex_ai", format!("cannot read Google credentials file {src}: {e}")))?
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| auth_error("vertex_ai", format!("invalid Google credentials JSON: {e}")))
}

/// Builds the RS256-signed JWT assertion for the service-account flow.
pub fn service_account_assertion(sa: &Value, now: u64) -> Result<String, LvError> {
    let email = sa["client_email"]
        .as_str()
        .ok_or_else(|| auth_error("vertex_ai", "service account JSON has no client_email"))?;
    let pem =
        sa["private_key"].as_str().ok_or_else(|| auth_error("vertex_ai", "service account JSON has no private_key"))?;
    let token_uri = sa["token_uri"].as_str().unwrap_or(GOOGLE_TOKEN_URI);
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = sa["private_key_id"].as_str().map(String::from);
    let claims =
        serde_json::json!({"iss": email, "scope": GOOGLE_SCOPE, "aud": token_uri, "iat": now, "exp": now + 3600});
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes())
        .map_err(|e| auth_error("vertex_ai", format!("invalid service account private key: {e}")))?;
    jsonwebtoken::encode(&header, &claims, &key).map_err(|e| auth_error("vertex_ai", format!("cannot sign JWT: {e}")))
}

impl GoogleCredentials {
    /// Workload credentials from the GCE/GKE metadata server (`credentials.gcp_metadata_host`,
    /// `GCE_METADATA_HOST`, else `metadata.google.internal`).
    async fn metadata_server_token(&self, client: &reqwest::Client, target: &Target) -> Result<Resolved, LvError> {
        let host = target
            .credential("gcp_metadata_host")
            .or_else(|| env("GCE_METADATA_HOST"))
            .unwrap_or_else(|| "metadata.google.internal".into());
        let base = if host.starts_with("http") { host } else { format!("http://{host}") };
        self.cache
            .get_or_fetch(&format!("metadata:{base}"), || async {
                let get = |path: &str| {
                    client
                        .get(format!("{base}/computeMetadata/v1/{path}"))
                        .header("Metadata-Flavor", "Google")
                        .timeout(Duration::from_secs(2))
                        .send()
                };
                let unavailable = |e: String| {
                    auth_error(
                        "vertex_ai",
                        format!("no Google credentials: set credentials.vertex_credentials (service-account JSON or path), GOOGLE_APPLICATION_CREDENTIALS or credentials.access_token, or run where the metadata server is reachable ({e})"),
                    )
                };
                let resp = get("instance/service-accounts/default/token").await.map_err(|e| unavailable(e.to_string()))?;
                if !resp.status().is_success() {
                    return Err(unavailable(format!("metadata server returned {}", resp.status())));
                }
                let tok: Value = resp.json().await.map_err(|e| unavailable(e.to_string()))?;
                let token = tok["access_token"].as_str().ok_or_else(|| unavailable("no access_token".into()))?;
                let mut out = Resolved::from([("access_token".to_string(), token.to_string())]);
                if let Ok(r) = get("project/project-id").await
                    && r.status().is_success()
                    && let Ok(project) = r.text().await
                {
                    out.insert("vertex_project_default".into(), project.trim().to_string());
                }
                Ok((out, expires_in(&tok)))
            })
            .await
    }
}

impl CredentialSource for GoogleCredentials {
    fn resolve<'a>(&'a self, client: &'a reqwest::Client, target: &'a Target) -> ResolveFuture<'a> {
        Box::pin(async move {
            if target.credential("access_token").is_some() {
                return Ok(Resolved::new());
            }
            let Some(creds) = load_google_json(target)? else {
                return self.metadata_server_token(client, target).await;
            };
            let kind = creds["type"].as_str().unwrap_or("service_account").to_string();
            let cache_key =
                creds["client_email"].as_str().or(creds["client_id"].as_str()).unwrap_or_default().to_string();
            self.cache
                .get_or_fetch(&cache_key, || async {
                    let token_uri = creds["token_uri"].as_str().unwrap_or(GOOGLE_TOKEN_URI).to_string();
                    let resp = match kind.as_str() {
                        "service_account" => {
                            let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                            let assertion = service_account_assertion(&creds, now)?;
                            token_request(
                                client,
                                "vertex_ai",
                                &token_uri,
                                &[
                                    ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                                    ("assertion", &assertion),
                                ],
                            )
                            .await?
                        }
                        "authorized_user" => {
                            let field = |k: &str| creds[k].as_str().unwrap_or_default().to_string();
                            let (id, secret, refresh) =
                                (field("client_id"), field("client_secret"), field("refresh_token"));
                            token_request(
                                client,
                                "vertex_ai",
                                &token_uri,
                                &[
                                    ("grant_type", "refresh_token"),
                                    ("client_id", &id),
                                    ("client_secret", &secret),
                                    ("refresh_token", &refresh),
                                ],
                            )
                            .await?
                        }
                        other => {
                            return Err(auth_error(
                                "vertex_ai",
                                format!("unsupported Google credentials type `{other}`"),
                            ));
                        }
                    };
                    let token = resp["access_token"]
                        .as_str()
                        .ok_or_else(|| auth_error("vertex_ai", "token response has no access_token"))?;
                    let mut out = Resolved::from([("access_token".to_string(), token.to_string())]);
                    if let Some(p) = creds["project_id"].as_str().or(creds["quota_project_id"].as_str()) {
                        out.insert("vertex_project_default".into(), p.to_string());
                    }
                    Ok((out, expires_in(&resp)))
                })
                .await
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Azure Entra ID
// ---------------------------------------------------------------------------------------------

/// Entra ID client-credentials flow for Azure OpenAI. Used only when no API key is configured and
/// `azure_tenant_id` / `azure_client_id` / `azure_client_secret` (credentials or `AZURE_*`
/// environment variables) are available.
#[derive(Debug, Default)]
pub struct AzureEntra {
    cache: TokenCache,
}

const AZURE_SCOPE: &str = "https://cognitiveservices.azure.com/.default";

impl CredentialSource for AzureEntra {
    fn resolve<'a>(&'a self, client: &'a reqwest::Client, target: &'a Target) -> ResolveFuture<'a> {
        Box::pin(async move {
            if target.api_key.is_some() || env("AZURE_API_KEY").is_some() || target.credential("access_token").is_some()
            {
                return Ok(Resolved::new());
            }
            let get = |k: &str, e: &str| target.credential(k).or_else(|| env(e));
            let (Some(tenant), Some(id), Some(secret)) = (
                get("azure_tenant_id", "AZURE_TENANT_ID"),
                get("azure_client_id", "AZURE_CLIENT_ID"),
                get("azure_client_secret", "AZURE_CLIENT_SECRET"),
            ) else {
                return Ok(Resolved::new());
            };
            let authority = get("azure_authority_host", "AZURE_AUTHORITY_HOST")
                .unwrap_or_else(|| "https://login.microsoftonline.com".into());
            self.cache
                .get_or_fetch(&format!("{tenant}/{id}"), || async {
                    let url = format!("{}/{tenant}/oauth2/v2.0/token", authority.trim_end_matches('/'));
                    let resp = token_request(
                        client,
                        "azure",
                        &url,
                        &[
                            ("grant_type", "client_credentials"),
                            ("client_id", &id),
                            ("client_secret", &secret),
                            ("scope", AZURE_SCOPE),
                        ],
                    )
                    .await?;
                    let token = resp["access_token"]
                        .as_str()
                        .ok_or_else(|| auth_error("azure", "token response has no access_token"))?;
                    Ok((Resolved::from([("access_token".to_string(), token.to_string())]), expires_in(&resp)))
                })
                .await
        })
    }
}

// ---------------------------------------------------------------------------------------------
// AWS
// ---------------------------------------------------------------------------------------------

/// Static AWS credentials: explicit deployment credentials, then `AWS_*` environment variables,
/// then the shared credentials file profile (`credentials.aws_profile_name` / `AWS_PROFILE`).
pub fn static_aws_credentials(target: &Target) -> Option<AwsCredentials> {
    if let (Some(id), Some(secret)) = (
        target.credential("aws_access_key_id").or_else(|| env("AWS_ACCESS_KEY_ID")),
        target.credential("aws_secret_access_key").or_else(|| env("AWS_SECRET_ACCESS_KEY")),
    ) {
        let token = target.credential("aws_session_token").or_else(|| env("AWS_SESSION_TOKEN"));
        return Some(AwsCredentials { access_key_id: id, secret_access_key: secret, session_token: token });
    }
    let profile =
        target.credential("aws_profile_name").or_else(|| env("AWS_PROFILE")).unwrap_or_else(|| "default".into());
    let path = target
        .credential("aws_shared_credentials_file")
        .or_else(|| env("AWS_SHARED_CREDENTIALS_FILE"))
        .or_else(|| env("HOME").map(|h| format!("{h}/.aws/credentials")))?;
    profile_credentials(&std::fs::read_to_string(path).ok()?, &profile)
}

/// Parses one profile from an AWS shared credentials file.
pub fn profile_credentials(file: &str, profile: &str) -> Option<AwsCredentials> {
    let mut in_section = false;
    let mut vals: HashMap<String, String> = HashMap::new();
    for line in file.lines().map(str::trim) {
        if line.starts_with('[') {
            in_section = line.trim_matches(['[', ']']).trim() == profile;
        } else if in_section && let Some((k, v)) = line.split_once('=') {
            vals.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    Some(AwsCredentials {
        access_key_id: vals.remove("aws_access_key_id")?,
        secret_access_key: vals.remove("aws_secret_access_key")?,
        session_token: vals.remove("aws_session_token"),
    })
}

fn xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let start = xml.find(&format!("<{tag}>"))? + tag.len() + 2;
    let end = xml[start..].find(&format!("</{tag}>"))? + start;
    Some(&xml[start..end])
}

fn sts_endpoint(target: &Target, region: &str) -> String {
    target.credential("aws_sts_endpoint").unwrap_or_else(|| format!("https://sts.{region}.amazonaws.com"))
}

/// Parses the `Credentials` element of an STS response.
fn sts_credentials(xml: &str) -> Result<Resolved, LvError> {
    let field = |t: &str| {
        xml_tag(xml, t).map(String::from).ok_or_else(|| auth_error("bedrock", format!("STS response has no {t}")))
    };
    Ok(Resolved::from([
        ("aws_access_key_id".to_string(), field("AccessKeyId")?),
        ("aws_secret_access_key".to_string(), field("SecretAccessKey")?),
        ("aws_session_token".to_string(), field("SessionToken")?),
    ]))
}

async fn sts_call(
    client: &reqwest::Client,
    url: String,
    body: String,
    headers: Vec<(String, String)>,
    what: &str,
) -> Result<Resolved, LvError> {
    let mut rb = client.post(url).body(body).timeout(Duration::from_secs(30));
    for (k, v) in headers {
        rb = rb.header(k, v);
    }
    let resp = rb.send().await.map_err(|e| {
        LvError::new(ErrorKind::ApiConnection, format!("STS request failed: {e}")).with_provider("bedrock")
    })?;
    let status = resp.status();
    let xml = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let msg = xml_tag(&xml, "Message").unwrap_or("request failed");
        return Err(auth_error("bedrock", format!("STS {what} failed ({status}): {msg}")));
    }
    sts_credentials(&xml)
}

/// AWS credentials that need a network call, in order:
/// 1. `credentials.aws_role_name` with a web identity token file → `AssumeRoleWithWebIdentity`;
/// 2. `credentials.aws_role_name` → `AssumeRole`, signed with static or instance credentials;
/// 3. static credentials (config, environment, shared profile) → nothing to resolve;
/// 4. `AWS_ROLE_ARN` + `AWS_WEB_IDENTITY_TOKEN_FILE` (EKS IRSA) → `AssumeRoleWithWebIdentity`;
/// 5. the container's credentials: ECS task roles (`AWS_CONTAINER_CREDENTIALS_RELATIVE_URI`) and
///    EKS Pod Identity (`AWS_CONTAINER_CREDENTIALS_FULL_URI` with
///    `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE`);
/// 6. EC2 instance metadata (IMDSv2), unless `AWS_EC2_METADATA_DISABLED=true`.
#[derive(Debug, Default)]
pub struct AwsAssumeRole {
    cache: TokenCache,
}

impl AwsAssumeRole {
    async fn web_identity(
        &self,
        client: &reqwest::Client,
        target: &Target,
        role: &str,
        token_file: &str,
    ) -> Result<Resolved, LvError> {
        let region = target.region.clone().or_else(|| env("AWS_REGION")).unwrap_or_else(|| "us-east-1".into());
        self.cache
            .get_or_fetch(&format!("wi:{role}:{token_file}"), || async {
                let token = std::fs::read_to_string(token_file)
                    .map_err(|e| auth_error("bedrock", format!("cannot read web identity token {token_file}: {e}")))?;
                let session = target.credential("aws_session_name").unwrap_or_else(|| "llmvega".into());
                let body = format!(
                    "Action=AssumeRoleWithWebIdentity&Version=2011-06-15&RoleArn={}&RoleSessionName={}&WebIdentityToken={}&DurationSeconds=3600",
                    sigv4::uri_encode(role, false),
                    sigv4::uri_encode(&session, false),
                    sigv4::uri_encode(token.trim(), false)
                );
                let headers = vec![("content-type".to_string(), "application/x-www-form-urlencoded; charset=utf-8".to_string())];
                let url = format!("{}/", sts_endpoint(target, &region).trim_end_matches('/'));
                Ok((sts_call(client, url, body, headers, "AssumeRoleWithWebIdentity").await?, Duration::from_secs(3600)))
            })
            .await
    }

    /// The credentials ECS gives a task's role, or EKS Pod Identity a pod's, from the endpoint the
    /// container's environment names. `None` outside such a container.
    async fn container(&self, client: &reqwest::Client, target: &Target) -> Result<Option<AwsCredentials>, LvError> {
        let url = match (
            target.credential("aws_container_credentials_uri"),
            env("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"),
            env("AWS_CONTAINER_CREDENTIALS_FULL_URI"),
        ) {
            (Some(url), _, _) => url,
            (None, Some(path), _) => format!("http://169.254.170.2{path}"),
            (None, None, Some(url)) => url,
            (None, None, None) => return Ok(None),
        };
        let token = match (
            target.credential("aws_container_authorization_token"),
            env("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE"),
        ) {
            (Some(token), _) => Some(token),
            (None, Some(file)) => Some(
                std::fs::read_to_string(&file)
                    .map_err(|e| auth_error("bedrock", format!("cannot read {file}: {e}")))?
                    .trim()
                    .to_string(),
            ),
            (None, None) => env("AWS_CONTAINER_AUTHORIZATION_TOKEN"),
        };
        let resolved = self
            .cache
            .get_or_fetch(&format!("container:{url}"), || async {
                let mut request = client.get(&url).timeout(Duration::from_secs(5));
                if let Some(token) = &token {
                    request = request.header("authorization", token);
                }
                let resp = request
                    .send()
                    .await
                    .map_err(|e| auth_error("bedrock", format!("container credentials: {}", e.without_url())))?;
                let status = resp.status();
                if !status.is_success() {
                    return Err(auth_error("bedrock", format!("container credentials answered {status}")));
                }
                let creds: Value = resp
                    .json()
                    .await
                    .map_err(|e| auth_error("bedrock", format!("container credentials: {}", e.without_url())))?;
                let field = |k: &str| {
                    creds[k]
                        .as_str()
                        .map(String::from)
                        .ok_or_else(|| auth_error("bedrock", format!("container credentials have no {k}")))
                };
                // They last for hours and are renewed well before they end; fetch again often.
                Ok((
                    Resolved::from([
                        ("aws_access_key_id".to_string(), field("AccessKeyId")?),
                        ("aws_secret_access_key".to_string(), field("SecretAccessKey")?),
                        ("aws_session_token".to_string(), field("Token")?),
                    ]),
                    Duration::from_secs(900),
                ))
            })
            .await?;
        Ok(Some(AwsCredentials {
            access_key_id: resolved.get("aws_access_key_id").cloned().unwrap_or_default(),
            secret_access_key: resolved.get("aws_secret_access_key").cloned().unwrap_or_default(),
            session_token: resolved.get("aws_session_token").cloned(),
        }))
    }

    /// The machine's own credentials: the container's where it has them, else the instance's.
    async fn instance_metadata(
        &self,
        client: &reqwest::Client,
        target: &Target,
    ) -> Result<Option<AwsCredentials>, LvError> {
        if let Some(found) = self.container(client, target).await? {
            return Ok(Some(found));
        }
        if env("AWS_EC2_METADATA_DISABLED").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
            return Ok(None);
        }
        let base = target
            .credential("aws_imds_endpoint")
            .or_else(|| env("AWS_EC2_METADATA_SERVICE_ENDPOINT"))
            .unwrap_or_else(|| "http://169.254.169.254".into());
        let base = base.trim_end_matches('/').to_string();
        let resolved = self
            .cache
            .get_or_fetch(&format!("imds:{base}"), || async {
                let quick = Duration::from_secs(1);
                let none = || Ok((Resolved::new(), Duration::from_secs(300)));
                let Ok(tok) = client
                    .put(format!("{base}/latest/api/token"))
                    .header("x-aws-ec2-metadata-token-ttl-seconds", "21600")
                    .timeout(quick)
                    .send()
                    .await
                else {
                    return none(); // not on EC2
                };
                let token = tok.text().await.unwrap_or_default();
                let get = |path: String| {
                    client
                        .get(format!("{base}{path}"))
                        .header("x-aws-ec2-metadata-token", token.clone())
                        .timeout(quick)
                        .send()
                };
                let Ok(role) = get("/latest/meta-data/iam/security-credentials/".into()).await else { return none() };
                let role = role.text().await.unwrap_or_default().lines().next().unwrap_or_default().to_string();
                if role.is_empty() {
                    return none();
                }
                let creds: Value = get(format!("/latest/meta-data/iam/security-credentials/{role}"))
                    .await
                    .map_err(|e| auth_error("bedrock", format!("instance metadata: {e}")))?
                    .json()
                    .await
                    .map_err(|e| auth_error("bedrock", format!("instance metadata: {e}")))?;
                let field = |k: &str| {
                    creds[k]
                        .as_str()
                        .map(String::from)
                        .ok_or_else(|| auth_error("bedrock", format!("instance metadata has no {k}")))
                };
                // Instance credentials rotate hourly and stay valid well past rotation; refresh often.
                Ok((
                    Resolved::from([
                        ("aws_access_key_id".to_string(), field("AccessKeyId")?),
                        ("aws_secret_access_key".to_string(), field("SecretAccessKey")?),
                        ("aws_session_token".to_string(), field("Token")?),
                    ]),
                    Duration::from_secs(900),
                ))
            })
            .await?;
        Ok((!resolved.is_empty()).then(|| AwsCredentials {
            access_key_id: resolved["aws_access_key_id"].clone(),
            secret_access_key: resolved["aws_secret_access_key"].clone(),
            session_token: resolved.get("aws_session_token").cloned(),
        }))
    }
}

impl CredentialSource for AwsAssumeRole {
    fn resolve<'a>(&'a self, client: &'a reqwest::Client, target: &'a Target) -> ResolveFuture<'a> {
        Box::pin(async move {
            // Bedrock API keys need no AWS credentials.
            if target.api_key.is_some() || env("AWS_BEARER_TOKEN_BEDROCK").is_some() {
                return Ok(Resolved::new());
            }
            let role = target.credential("aws_role_name");
            let token_file = target.credential("aws_web_identity_token_file");
            if let (Some(role), Some(file)) = (&role, &token_file) {
                return self.web_identity(client, target, role, file).await;
            }
            let static_creds = static_aws_credentials(target);
            let Some(role) = role else {
                if static_creds.is_some() {
                    return Ok(Resolved::new());
                }
                if let (Some(role), Some(file)) = (env("AWS_ROLE_ARN"), env("AWS_WEB_IDENTITY_TOKEN_FILE")) {
                    return self.web_identity(client, target, &role, &file).await;
                }
                return Ok(match self.instance_metadata(client, target).await? {
                    Some(c) => {
                        let mut r = Resolved::from([
                            ("aws_access_key_id".to_string(), c.access_key_id),
                            ("aws_secret_access_key".to_string(), c.secret_access_key),
                        ]);
                        if let Some(t) = c.session_token {
                            r.insert("aws_session_token".into(), t);
                        }
                        r
                    }
                    None => Resolved::new(),
                });
            };
            let base = match static_creds {
                Some(c) => c,
                None => self
                    .instance_metadata(client, target)
                    .await?
                    .ok_or_else(|| auth_error("bedrock", "assuming a role needs base AWS credentials"))?,
            };
            let region = target.region.clone().or_else(|| env("AWS_REGION")).unwrap_or_else(|| "us-east-1".into());
            let session = target.credential("aws_session_name").unwrap_or_else(|| "llmvega".into());
            self.cache
                .get_or_fetch(&format!("{}:{role}", base.access_key_id), || async {
                    let endpoint = sts_endpoint(target, &region);
                    let body = format!(
                        "Action=AssumeRole&Version=2011-06-15&RoleArn={}&RoleSessionName={}&DurationSeconds=3600",
                        sigv4::uri_encode(&role, false),
                        sigv4::uri_encode(&session, false)
                    );
                    let host = endpoint
                        .split("://")
                        .nth(1)
                        .unwrap_or(&endpoint)
                        .split('/')
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    let headers = sigv4::sign_post_with_type(
                        &host,
                        "/",
                        body.as_bytes(),
                        "application/x-www-form-urlencoded; charset=utf-8",
                        &base,
                        &region,
                        "sts",
                        SystemTime::now(),
                    );
                    let url = format!("{}/", endpoint.trim_end_matches('/'));
                    Ok((sts_call(client, url, body, headers, "AssumeRole").await?, Duration::from_secs(3600)))
                })
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test]
    async fn cache_reuses_until_refresh_margin() {
        let cache = TokenCache::default();
        let calls = AtomicU32::new(0);
        let fetch = |ttl: u64| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move { Ok((Resolved::from([("t".to_string(), n.to_string())]), Duration::from_secs(ttl))) }
        };
        assert_eq!(cache.get_or_fetch("k", || fetch(3600)).await.unwrap()["t"], "0");
        assert_eq!(cache.get_or_fetch("k", || fetch(3600)).await.unwrap()["t"], "0");
        // A token inside the refresh margin is refetched.
        assert_eq!(cache.get_or_fetch("short", || fetch(30)).await.unwrap()["t"], "1");
        assert_eq!(cache.get_or_fetch("short", || fetch(30)).await.unwrap()["t"], "2");
    }

    #[test]
    fn parses_shared_credentials_profiles() {
        let file = "[default]\naws_access_key_id = AK1\naws_secret_access_key = SK1\n\n[prod]\naws_access_key_id=AK2\naws_secret_access_key=SK2\naws_session_token=TK2\n";
        let d = profile_credentials(file, "default").unwrap();
        assert_eq!((d.access_key_id.as_str(), d.session_token), ("AK1", None));
        let p = profile_credentials(file, "prod").unwrap();
        assert_eq!((p.access_key_id.as_str(), p.session_token.as_deref()), ("AK2", Some("TK2")));
        assert!(profile_credentials(file, "missing").is_none());
    }

    #[test]
    fn extracts_xml_fields() {
        let xml = "<AssumeRoleResult><Credentials><AccessKeyId>ASIA1</AccessKeyId><SessionToken>tok</SessionToken></Credentials></AssumeRoleResult>";
        assert_eq!(xml_tag(xml, "AccessKeyId"), Some("ASIA1"));
        assert_eq!(xml_tag(xml, "SessionToken"), Some("tok"));
        assert_eq!(xml_tag(xml, "Nope"), None);
    }

    #[test]
    fn service_account_jwt_has_expected_claims() {
        let key = include_str!("../tests/fixtures/test-service-account-key.pem");
        let sa = serde_json::json!({"client_email": "sa@proj.iam.gserviceaccount.com", "private_key": key, "private_key_id": "kid1", "token_uri": "http://x/token"});
        let jwt = service_account_assertion(&sa, 1_000).unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let decode = |s: &str| -> Value {
            let b = base64url_decode(s);
            serde_json::from_slice(&b).unwrap()
        };
        assert_eq!(decode(parts[0])["alg"], "RS256");
        assert_eq!(decode(parts[0])["kid"], "kid1");
        let claims = decode(parts[1]);
        assert_eq!(claims["iss"], "sa@proj.iam.gserviceaccount.com");
        assert_eq!(claims["aud"], "http://x/token");
        assert_eq!(claims["scope"], GOOGLE_SCOPE);
        assert_eq!(claims["exp"], 4_600);
        assert!(
            service_account_assertion(&serde_json::json!({"client_email": "x", "private_key": "nope"}), 0).is_err()
        );
    }

    fn base64url_decode(s: &str) -> Vec<u8> {
        let val = |c: u8| match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            _ => 63,
        } as u32;
        let bytes: Vec<u32> = s.bytes().map(val).collect();
        let mut out = Vec::new();
        for chunk in bytes.chunks(4) {
            let mut n = 0u32;
            for (i, v) in chunk.iter().enumerate() {
                n |= v << (18 - 6 * i);
            }
            out.push((n >> 16) as u8);
            if chunk.len() > 2 {
                out.push((n >> 8) as u8);
            }
            if chunk.len() > 3 {
                out.push(n as u8);
            }
        }
        out
    }
}
