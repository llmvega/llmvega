//! The configuration file read from object storage: `s3://bucket/key` or `gs://bucket/object`.
//!
//! S3 is called signed with SigV4. Credentials are found as for a Bedrock deployment (the `AWS_*`
//! variables, a profile, an assumed role, a web identity or the instance's role). The region is
//! `AWS_REGION` or `AWS_DEFAULT_REGION`, and `AWS_ENDPOINT_URL_S3` or `AWS_ENDPOINT_URL` name
//! another S3-compatible server. Cloud Storage is called with a token found as for Vertex AI
//! (`GOOGLE_APPLICATION_CREDENTIALS` or the metadata server); `STORAGE_EMULATOR_HOST` names
//! another server.

use std::{collections::BTreeMap, time::SystemTime};

use lv_config::{AwsSecretsManagerConfig, GoogleSecretManagerConfig};
use lv_providers::sigv4::{self, SigningInput};

use crate::{aws::Aws, excerpt, google::Google};

/// SHA-256 of an empty body, which a GET sends.
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Whether `location` names object storage rather than a file on this machine.
pub fn is_remote(location: &str) -> bool {
    location.starts_with("s3://") || location.starts_with("gs://")
}

/// Reads the configuration file at `location`. `env` gives environment variables.
pub async fn fetch(location: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let http =
        reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).build().map_err(|e| e.to_string())?;
    let (scheme, rest) = location.split_once("://").ok_or_else(|| format!("`{location}` is not a location"))?;
    let (bucket, object) = rest.split_once('/').filter(|(b, o)| !b.is_empty() && !o.is_empty()).ok_or_else(|| {
        format!("`{location}` must name a bucket and an object: {scheme}://bucket/path/to/llmvega.yaml")
    })?;
    let body = match scheme {
        "s3" => s3(&http, bucket, object, env).await,
        "gs" => gcs(&http, bucket, object, env).await,
        _ => Err(format!("`{scheme}://` is not supported; use a file, s3:// or gs://")),
    }
    .map_err(|e| format!("cannot read the configuration from {location}: {e}"))?;
    String::from_utf8(body).map_err(|_| format!("the configuration at {location} is not UTF-8 text"))
}

async fn s3(
    http: &reqwest::Client,
    bucket: &str,
    object: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<u8>, String> {
    let region = env("AWS_REGION")
        .or_else(|| env("AWS_DEFAULT_REGION"))
        .filter(|r| !r.is_empty())
        .ok_or("set AWS_REGION to the bucket's region")?;
    let object = sigv4::uri_encode(object, true);
    // A custom endpoint and a bucket name with dots are addressed by path: a dotted name does not
    // match the certificate of `*.s3.<region>.amazonaws.com`.
    let (scheme, host, path) = match env("AWS_ENDPOINT_URL_S3").or_else(|| env("AWS_ENDPOINT_URL")) {
        Some(endpoint) => {
            let (scheme, host) =
                endpoint.trim_end_matches('/').split_once("://").ok_or("AWS_ENDPOINT_URL is not a URL")?;
            (scheme.to_string(), host.to_string(), format!("/{}/{object}", sigv4::uri_encode(bucket, false)))
        }
        None if bucket.contains('.') => {
            ("https".into(), format!("s3.{region}.amazonaws.com"), format!("/{bucket}/{object}"))
        }
        None => ("https".into(), format!("{bucket}.s3.{region}.amazonaws.com"), format!("/{object}")),
    };
    // Keys in the environment are taken through `env`; profiles and roles as for Bedrock.
    let credentials: BTreeMap<String, String> = [
        ("aws_access_key_id", "AWS_ACCESS_KEY_ID"),
        ("aws_secret_access_key", "AWS_SECRET_ACCESS_KEY"),
        ("aws_session_token", "AWS_SESSION_TOKEN"),
    ]
    .into_iter()
    .filter_map(|(key, var)| env(var).filter(|v| !v.is_empty()).map(|v| (key.to_string(), v)))
    .collect();
    let aws = Aws::new(AwsSecretsManagerConfig { region: region.clone(), endpoint: None, credentials });
    let creds = aws.credentials(http).await?;
    let (amz_date, date) = sigv4::amz_date(SystemTime::now());
    let mut headers = vec![
        ("host".to_string(), host.clone()),
        ("x-amz-content-sha256".to_string(), EMPTY_SHA256.to_string()),
        ("x-amz-date".to_string(), amz_date.clone()),
    ];
    if let Some(token) = &creds.session_token {
        headers.push(("x-amz-security-token".to_string(), token.clone()));
    }
    let signature = sigv4::compute(
        &SigningInput {
            method: "GET",
            canonical_uri: &path,
            canonical_query: "",
            headers: &headers,
            payload: b"",
            region: &region,
            service: "s3",
            amz_date: &amz_date,
        },
        &creds,
    );
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{date}/{region}/s3/aws4_request, SignedHeaders={}, Signature={}",
        creds.access_key_id, signature.signed_headers, signature.signature
    );
    let mut request = http.get(format!("{scheme}://{host}{path}")).header("authorization", authorization);
    for (name, value) in headers.into_iter().filter(|(n, _)| n != "host") {
        request = request.header(name, value);
    }
    answer(request.send().await).await
}

async fn gcs(
    http: &reqwest::Client,
    bucket: &str,
    object: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<u8>, String> {
    let base = match env("STORAGE_EMULATOR_HOST") {
        Some(host) if host.contains("://") => host.trim_end_matches('/').to_string(),
        Some(host) => format!("http://{}", host.trim_end_matches('/')),
        None => "https://storage.googleapis.com".to_string(),
    };
    let url = format!(
        "{base}/storage/v1/b/{}/o/{}?alt=media",
        sigv4::uri_encode(bucket, false),
        sigv4::uri_encode(object, false)
    );
    let mut request = http.get(url);
    // An emulator takes no token.
    if env("STORAGE_EMULATOR_HOST").is_none() {
        let google = Google::new(GoogleSecretManagerConfig {
            project: String::new(),
            endpoint: None,
            credentials: BTreeMap::new(),
        });
        request = request.bearer_auth(google.token(http).await?);
    }
    answer(request.send().await).await
}

async fn answer(sent: reqwest::Result<reqwest::Response>) -> Result<Vec<u8>, String> {
    let resp = sent.map_err(|e| format!("cannot reach it: {}", e.without_url()))?;
    let status = resp.status();
    let body = resp.bytes().await.map_err(|e| format!("the answer broke off: {}", e.without_url()))?;
    if status.is_success() {
        Ok(body.to_vec())
    } else {
        Err(format!("the store answered {status}: {}", excerpt(&String::from_utf8_lossy(&body))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_object_storage_is_remote() {
        assert!(is_remote("s3://bucket/llmvega.yaml"));
        assert!(is_remote("gs://bucket/conf/llmvega.yaml"));
        assert!(!is_remote("llmvega.yaml"));
        assert!(!is_remote("/etc/llmvega/llmvega.yaml"));
    }

    #[tokio::test]
    async fn a_location_must_name_a_bucket_and_an_object() {
        let none = |_: &str| None;
        for bad in ["s3://bucket", "s3://bucket/", "gs:///object"] {
            let err = fetch(bad, &none).await.unwrap_err();
            assert!(err.contains("must name a bucket and an object"), "{bad}: {err}");
        }
        let err = fetch("s3://bucket/llmvega.yaml", &none).await.unwrap_err();
        assert!(err.contains("AWS_REGION"), "{err}");
    }

    /// A one-request-at-a-time HTTP server answering `body` (or 404 for other paths), that keeps
    /// what it was asked: the request line and headers.
    async fn store(path: &'static str, body: &'static str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                kept.lock().unwrap().push(head.clone());
                let line = head.lines().next().unwrap_or_default().to_string();
                let (status, body) = if line.starts_with(&format!("GET {path} ")) {
                    ("200 OK", body)
                } else {
                    ("404 Not Found", "NoSuchKey")
                };
                let reply =
                    format!("HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                socket.write_all(reply.as_bytes()).await.ok();
            }
        });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn s3_is_read_signed_from_the_named_region_and_endpoint() {
        let (endpoint, seen) = store("/configs/prod/llmvega.yaml", "server: {port: 4000}\n").await;
        let env = move |name: &str| match name {
            "AWS_REGION" => Some("eu-west-2".to_string()),
            "AWS_ENDPOINT_URL_S3" => Some(endpoint.clone()),
            "AWS_ACCESS_KEY_ID" => Some("AKIDCONFIG".to_string()),
            "AWS_SECRET_ACCESS_KEY" => Some("secret".to_string()),
            _ => None,
        };
        let text = fetch("s3://configs/prod/llmvega.yaml", &env).await.unwrap();
        assert_eq!(text, "server: {port: 4000}\n");
        let head = seen.lock().unwrap()[0].to_ascii_lowercase();
        assert!(head.contains("credential=akidconfig/"), "{head}");
        assert!(head.contains("/eu-west-2/s3/aws4_request"), "{head}");
        assert!(head.contains(&format!("x-amz-content-sha256: {EMPTY_SHA256}")), "{head}");

        let err = fetch("s3://configs/missing.yaml", &env).await.unwrap_err();
        assert!(err.contains("404") && err.contains("s3://configs/missing.yaml"), "{err}");
    }

    #[tokio::test]
    async fn cloud_storage_is_read_through_its_json_api() {
        let (endpoint, seen) = store("/storage/v1/b/configs/o/prod%2Fllmvega.yaml?alt=media", "auth: {}\n").await;
        let env = move |name: &str| (name == "STORAGE_EMULATOR_HOST").then(|| endpoint.clone());
        assert_eq!(fetch("gs://configs/prod/llmvega.yaml", &env).await.unwrap(), "auth: {}\n");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }
}
