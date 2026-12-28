//! Request-time tokens for the enterprise providers: OAuth client credentials (Databricks, SAP AI
//! Core), IBM Cloud IAM API-key exchange (watsonx.ai) and key-pair JWTs (Snowflake).
//!
//! Each source returns `access_token` (and, for SAP, the AI API address from its service key) for
//! `Target::credentials`, cached until shortly before it expires.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use lv_types::{ErrorKind, LvError};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    Target,
    auth::{CredentialSource, ResolveFuture, Resolved, TokenCache},
};

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn auth_error(provider: &str, msg: impl Into<String>) -> LvError {
    LvError::new(ErrorKind::Authentication, msg).with_provider(provider)
}

/// A credential from the deployment, else from the environment.
fn get(target: &Target, name: &str, env_var: &str) -> Option<String> {
    target.credential(name).or_else(|| env(env_var))
}

/// A short, stable key for caching a token by the secret that bought it.
fn cache_key(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    hex::encode(&h.finalize()[..16])
}

/// POSTs a form to a token endpoint, with HTTP basic auth when given, and returns the JSON answer.
async fn token_request(
    client: &reqwest::Client,
    provider: &str,
    url: &str,
    basic: Option<(&str, &str)>,
    form: &[(&str, &str)],
) -> Result<Value, LvError> {
    let mut req = client.post(url).form(form).header("accept", "application/json").timeout(Duration::from_secs(30));
    if let Some((user, pass)) = basic {
        req = req.basic_auth(user, Some(pass));
    }
    let resp = req.send().await.map_err(|e| {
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

fn access_token(provider: &str, resp: &Value) -> Result<String, LvError> {
    resp["access_token"]
        .as_str()
        .filter(|t| !t.is_empty())
        .map(String::from)
        .ok_or_else(|| auth_error(provider, "token response has no access_token"))
}

fn expires_in(v: &Value) -> Duration {
    Duration::from_secs(
        v.get("expires_in").and_then(|e| e.as_u64().or_else(|| e.as_str()?.parse().ok())).unwrap_or(3600),
    )
}

fn token(value: String) -> Resolved {
    Resolved::from([("access_token".to_string(), value)])
}

// ---------------------------------------------------------------------------------------------
// Databricks
// ---------------------------------------------------------------------------------------------

/// Databricks OAuth machine-to-machine: a service principal's client id and secret
/// (`databricks_client_id` / `databricks_client_secret`, or `DATABRICKS_CLIENT_ID` /
/// `DATABRICKS_CLIENT_SECRET`) exchanged at the workspace's `/oidc/v1/token`. Not used when the
/// deployment has a personal access token (`api_key` or `DATABRICKS_TOKEN`).
#[derive(Debug, Default)]
pub struct DatabricksOAuth {
    cache: TokenCache,
}

/// The workspace address: the deployment's `api_base` (with or without `/serving-endpoints`), else
/// `DATABRICKS_HOST`.
pub(crate) fn databricks_workspace(target: &Target) -> Option<String> {
    let base = target.api_base.clone().or_else(|| env("DATABRICKS_HOST"))?;
    let base = base.trim_end_matches('/');
    let base = base.strip_suffix("/serving-endpoints").unwrap_or(base);
    Some(if base.contains("://") { base.to_string() } else { format!("https://{base}") })
}

impl CredentialSource for DatabricksOAuth {
    fn resolve<'a>(&'a self, client: &'a reqwest::Client, target: &'a Target) -> ResolveFuture<'a> {
        Box::pin(async move {
            if target.api_key.is_some() || target.credential("access_token").is_some() {
                return Ok(Resolved::new());
            }
            let (Some(id), Some(secret)) = (
                get(target, "databricks_client_id", "DATABRICKS_CLIENT_ID"),
                get(target, "databricks_client_secret", "DATABRICKS_CLIENT_SECRET"),
            ) else {
                return Ok(Resolved::new());
            };
            let url = match target.credential("databricks_token_url") {
                Some(u) => u,
                None => {
                    let ws = databricks_workspace(target).ok_or_else(|| {
                        LvError::bad_request("databricks needs `api_base` (the workspace address) or DATABRICKS_HOST")
                            .with_provider("databricks")
                    })?;
                    format!("{ws}/oidc/v1/token")
                }
            };
            self.cache
                .get_or_fetch(&cache_key(&[&url, &id, &secret]), || async {
                    let resp = token_request(
                        client,
                        "databricks",
                        &url,
                        Some((&id, &secret)),
                        &[("grant_type", "client_credentials"), ("scope", "all-apis")],
                    )
                    .await?;
                    Ok((token(access_token("databricks", &resp)?), expires_in(&resp)))
                })
                .await
        })
    }
}

// ---------------------------------------------------------------------------------------------
// SAP AI Core
// ---------------------------------------------------------------------------------------------

/// SAP AI Core's service key: its OAuth client and the AI API's address. From
/// `credentials.sap_service_key` or `AICORE_SERVICE_KEY` (the key's JSON), or from the separate
/// `sap_client_id`, `sap_client_secret`, `sap_auth_url` credentials (`AICORE_CLIENT_ID`,
/// `AICORE_CLIENT_SECRET`, `AICORE_AUTH_URL`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SapServiceKey {
    pub client_id: String,
    pub client_secret: String,
    pub auth_url: String,
    pub api_url: Option<String>,
}

pub(crate) fn sap_service_key(target: &Target) -> Result<Option<SapServiceKey>, LvError> {
    if let Some(text) = get(target, "sap_service_key", "AICORE_SERVICE_KEY") {
        let text = if text.trim_start().starts_with('{') {
            text
        } else {
            std::fs::read_to_string(&text)
                .map_err(|e| auth_error("sap", format!("cannot read the SAP AI Core service key {text}: {e}")))?
        };
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| auth_error("sap", format!("invalid SAP AI Core service key JSON: {e}")))?;
        let field = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .map(String::from)
                .ok_or_else(|| auth_error("sap", format!("the SAP AI Core service key has no `{k}`")))
        };
        return Ok(Some(SapServiceKey {
            client_id: field("clientid")?,
            client_secret: field("clientsecret")?,
            auth_url: field("url")?,
            api_url: v.pointer("/serviceurls/AI_API_URL").and_then(Value::as_str).map(String::from),
        }));
    }
    let (Some(client_id), Some(client_secret), Some(auth_url)) = (
        get(target, "sap_client_id", "AICORE_CLIENT_ID"),
        get(target, "sap_client_secret", "AICORE_CLIENT_SECRET"),
        get(target, "sap_auth_url", "AICORE_AUTH_URL"),
    ) else {
        return Ok(None);
    };
    Ok(Some(SapServiceKey { client_id, client_secret, auth_url, api_url: env("AICORE_BASE_URL") }))
}

/// SAP AI Core OAuth client credentials, at `<url>/oauth/token` of the service key.
#[derive(Debug, Default)]
pub struct SapOAuth {
    cache: TokenCache,
}

impl CredentialSource for SapOAuth {
    fn resolve<'a>(&'a self, client: &'a reqwest::Client, target: &'a Target) -> ResolveFuture<'a> {
        Box::pin(async move {
            if target.credential("access_token").is_some() {
                return Ok(Resolved::new());
            }
            let Some(key) = sap_service_key(target)? else {
                return Ok(Resolved::new());
            };
            let auth = key.auth_url.trim_end_matches('/');
            let url = if auth.ends_with("/oauth/token") { auth.to_string() } else { format!("{auth}/oauth/token") };
            let mut out = self
                .cache
                .get_or_fetch(&cache_key(&[&url, &key.client_id, &key.client_secret]), || async {
                    let resp = token_request(
                        client,
                        "sap",
                        &url,
                        Some((&key.client_id, &key.client_secret)),
                        &[("grant_type", "client_credentials")],
                    )
                    .await?;
                    Ok((token(access_token("sap", &resp)?), expires_in(&resp)))
                })
                .await?;
            if let Some(api) = key.api_url {
                out.insert("sap_api_url".into(), api);
            }
            Ok(out)
        })
    }
}

// ---------------------------------------------------------------------------------------------
// IBM Cloud IAM (watsonx.ai)
// ---------------------------------------------------------------------------------------------

const IBM_IAM_URL: &str = "https://iam.cloud.ibm.com/identity/token";

/// Exchanges an IBM Cloud API key (`api_key`, `WATSONX_APIKEY` or `WATSONX_API_KEY`) for an IAM
/// access token at `credentials.watsonx_iam_url`, `WATSONX_IAM_URL` or IBM Cloud's IAM. Not used
/// when the deployment has a token already (`credentials.access_token` or `WATSONX_TOKEN`).
#[derive(Debug, Default)]
pub struct IbmIam {
    cache: TokenCache,
}

impl CredentialSource for IbmIam {
    fn resolve<'a>(&'a self, client: &'a reqwest::Client, target: &'a Target) -> ResolveFuture<'a> {
        Box::pin(async move {
            if target.credential("access_token").is_some() {
                return Ok(Resolved::new());
            }
            // A deployment's own key comes before anything in the gateway's environment.
            let own = target.api_key.as_ref().map(|k| k.expose().to_string()).filter(|k| !k.is_empty());
            if own.is_none()
                && let Some(t) = env("WATSONX_TOKEN")
            {
                return Ok(token(t));
            }
            let Some(key) = own.or_else(|| env("WATSONX_APIKEY")).or_else(|| env("WATSONX_API_KEY")) else {
                return Err(auth_error(
                    "watsonx",
                    "no IBM Cloud API key for watsonx: set `api_key` on the deployment or WATSONX_APIKEY",
                ));
            };
            let url = get(target, "watsonx_iam_url", "WATSONX_IAM_URL").unwrap_or_else(|| IBM_IAM_URL.into());
            self.cache
                .get_or_fetch(&cache_key(&[&url, &key]), || async {
                    let resp = token_request(
                        client,
                        "watsonx",
                        &url,
                        None,
                        &[("grant_type", "urn:ibm:params:oauth:grant-type:apikey"), ("apikey", &key)],
                    )
                    .await?;
                    Ok((token(access_token("watsonx", &resp)?), expires_in(&resp)))
                })
                .await
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Snowflake key-pair JWT
// ---------------------------------------------------------------------------------------------

/// Snowflake key-pair authentication: a JWT signed with the user's RSA key
/// (`snowflake_private_key`, PEM inline or a file path, or `SNOWFLAKE_PRIVATE_KEY` /
/// `SNOWFLAKE_PRIVATE_KEY_PATH`) for `snowflake_account` and `snowflake_user` (`SNOWFLAKE_ACCOUNT`,
/// `SNOWFLAKE_USER`). Not used when the deployment has a programmatic access token (`api_key` or
/// `SNOWFLAKE_PAT`). Returns `access_token` and `snowflake_token_type` (`KEYPAIR_JWT`).
#[derive(Debug, Default)]
pub struct SnowflakeJwt {
    cache: TokenCache,
}

/// Snowflake's JWT lifetime limit is one hour.
const SNOWFLAKE_JWT_TTL: u64 = 3540;

/// The account part of the issuer: upper case, without any region or cloud after a dot.
pub(crate) fn snowflake_account_for_jwt(account: &str) -> String {
    let account = account.trim().trim_start_matches("https://");
    let account = account.split(".snowflakecomputing.com").next().unwrap_or(account);
    account.split('.').next().unwrap_or(account).to_uppercase()
}

impl CredentialSource for SnowflakeJwt {
    fn resolve<'a>(&'a self, _client: &'a reqwest::Client, target: &'a Target) -> ResolveFuture<'a> {
        Box::pin(async move {
            if target.api_key.is_some() || env("SNOWFLAKE_PAT").is_some() || target.credential("access_token").is_some()
            {
                return Ok(Resolved::new());
            }
            let pem = match get(target, "snowflake_private_key", "SNOWFLAKE_PRIVATE_KEY") {
                Some(p) if p.contains("-----BEGIN") => Some(p),
                Some(path) => Some(read_key_file(&path)?),
                None => env("SNOWFLAKE_PRIVATE_KEY_PATH").map(|p| read_key_file(&p)).transpose()?,
            };
            let Some(pem) = pem else {
                return Ok(Resolved::new());
            };
            let account = get(target, "snowflake_account", "SNOWFLAKE_ACCOUNT").ok_or_else(|| {
                auth_error("snowflake", "key-pair authentication needs snowflake_account (or SNOWFLAKE_ACCOUNT)")
            })?;
            let user = get(target, "snowflake_user", "SNOWFLAKE_USER").ok_or_else(|| {
                auth_error("snowflake", "key-pair authentication needs snowflake_user (or SNOWFLAKE_USER)")
            })?;
            let fingerprint = match get(target, "snowflake_public_key_fp", "SNOWFLAKE_PUBLIC_KEY_FP") {
                Some(fp) => fp.trim().trim_start_matches("SHA256:").to_string(),
                None => rsa_public_key_fingerprint(&pem).map_err(|e| auth_error("snowflake", e))?,
            };
            let account = snowflake_account_for_jwt(&account);
            let user = user.to_uppercase();
            self.cache
                .get_or_fetch(&cache_key(&[&account, &user, &pem]), || async {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                    let claims = serde_json::json!({
                        "iss": format!("{account}.{user}.SHA256:{fingerprint}"),
                        "sub": format!("{account}.{user}"),
                        "iat": now,
                        "exp": now + SNOWFLAKE_JWT_TTL,
                    });
                    let key = jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes())
                        .map_err(|e| auth_error("snowflake", format!("invalid Snowflake private key: {e}")))?;
                    let jwt =
                        jsonwebtoken::encode(&jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256), &claims, &key)
                            .map_err(|e| auth_error("snowflake", format!("cannot sign the Snowflake JWT: {e}")))?;
                    let mut out = token(jwt);
                    out.insert("snowflake_token_type".into(), "KEYPAIR_JWT".into());
                    Ok((out, Duration::from_secs(SNOWFLAKE_JWT_TTL)))
                })
                .await
        })
    }
}

fn read_key_file(path: &str) -> Result<String, LvError> {
    std::fs::read_to_string(path)
        .map_err(|e| auth_error("snowflake", format!("cannot read the private key {path}: {e}")))
}

// ---------------------------------------------------------------------------------------------
// RSA keys
// ---------------------------------------------------------------------------------------------

/// The DER bytes inside a PEM block, and its label.
pub(crate) fn pem_der(pem: &str) -> Result<(String, Vec<u8>), String> {
    let begin = pem.find("-----BEGIN ").ok_or("not a PEM key")?;
    let rest = &pem[begin + 11..];
    let label_end = rest.find("-----").ok_or("not a PEM key")?;
    let label = rest[..label_end].to_string();
    let body = &rest[label_end + 5..];
    let end = body.find("-----END").ok_or("not a PEM key")?;
    let b64: String = body[..end].chars().filter(|c| !c.is_whitespace()).collect();
    let der = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| format!("invalid PEM: {e}"))?;
    Ok((label, der))
}

/// One DER element: its tag, its contents, and what follows it.
pub(crate) fn der_next(input: &[u8]) -> Result<(u8, &[u8], &[u8]), String> {
    let bad = || "malformed key".to_string();
    let (&tag, rest) = input.split_first().ok_or_else(bad)?;
    let (&first, rest) = rest.split_first().ok_or_else(bad)?;
    let (len, rest) = if first < 0x80 {
        (first as usize, rest)
    } else {
        let n = (first & 0x7f) as usize;
        if n == 0 || n > 4 || rest.len() < n {
            return Err(bad());
        }
        (rest[..n].iter().fold(0usize, |a, b| (a << 8) | *b as usize), &rest[n..])
    };
    if rest.len() < len {
        return Err(bad());
    }
    Ok((tag, &rest[..len], &rest[len..]))
}

fn der_encode(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes: Vec<u8> = len.to_be_bytes().into_iter().skip_while(|b| *b == 0).collect();
        out.push(0x80 | bytes.len() as u8);
        out.extend(bytes);
    }
    out.extend_from_slice(content);
    out
}

/// The DER `SubjectPublicKeyInfo` of an unencrypted RSA private key in PKCS #8 (`PRIVATE KEY`) or
/// PKCS #1 (`RSA PRIVATE KEY`) PEM.
pub(crate) fn rsa_public_key_der(pem: &str) -> Result<Vec<u8>, String> {
    let (label, der) = pem_der(pem)?;
    let rsa_key: Vec<u8> = match label.as_str() {
        "RSA PRIVATE KEY" => der,
        "PRIVATE KEY" => {
            // PrivateKeyInfo ::= SEQUENCE { version, algorithm, OCTET STRING privateKey }
            let (_, info, _) = der_next(&der)?;
            let (_, _, rest) = der_next(info)?;
            let (_, _, rest) = der_next(rest)?;
            let (tag, key, _) = der_next(rest)?;
            if tag != 0x04 {
                return Err("malformed PKCS #8 key".into());
            }
            key.to_vec()
        }
        "ENCRYPTED PRIVATE KEY" => {
            return Err(
                "encrypted private keys are not supported: give the key unencrypted, kept in a secret manager".into()
            );
        }
        other => return Err(format!("`{other}` is not an RSA private key")),
    };
    // RSAPrivateKey ::= SEQUENCE { version, modulus, publicExponent, ... }
    let (_, seq, _) = der_next(&rsa_key)?;
    let (_, _, rest) = der_next(seq)?;
    let (t1, modulus, rest) = der_next(rest)?;
    let (t2, exponent, _) = der_next(rest)?;
    if t1 != 0x02 || t2 != 0x02 {
        return Err("malformed RSA key".into());
    }
    let public = der_encode(0x30, &[der_encode(0x02, modulus), der_encode(0x02, exponent)].concat());
    // AlgorithmIdentifier { rsaEncryption, NULL }
    let algorithm: &[u8] = &[0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00];
    let bits = der_encode(0x03, &[&[0u8][..], &public].concat());
    Ok(der_encode(0x30, &[algorithm, &bits[..]].concat()))
}

/// Base64 of the SHA-256 of the public key, as Snowflake shows it in `RSA_PUBLIC_KEY_FP`.
pub fn rsa_public_key_fingerprint(pem: &str) -> Result<String, String> {
    let spki = rsa_public_key_der(pem)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(Sha256::digest(&spki)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = include_str!("../tests/fixtures/test-service-account-key.pem");

    #[test]
    fn fingerprint_matches_openssl() {
        // openssl pkey -in test-service-account-key.pem -pubout -outform DER | openssl dgst -sha256 -binary | base64
        assert_eq!(
            rsa_public_key_fingerprint(KEY).unwrap(),
            include_str!("../tests/fixtures/test-key-fingerprint.txt").trim()
        );
    }

    #[test]
    fn refuses_what_it_cannot_read() {
        assert!(rsa_public_key_fingerprint("nonsense").is_err());
        assert!(
            rsa_public_key_fingerprint(
                "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----"
            )
            .unwrap_err()
            .contains("encrypted")
        );
    }

    #[test]
    fn account_identifiers() {
        assert_eq!(snowflake_account_for_jwt("myorg-myaccount"), "MYORG-MYACCOUNT");
        assert_eq!(snowflake_account_for_jwt("xy12345.us-east-2.aws"), "XY12345");
        assert_eq!(snowflake_account_for_jwt("https://xy12345.eu-west-1.snowflakecomputing.com"), "XY12345");
    }
}
