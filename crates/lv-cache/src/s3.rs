//! An S3 bucket, or one in a store that speaks S3's API, signed with Signature Version 4.

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use lv_providers::sigv4::{self, AwsCredentials, SigningInput};
use reqwest::{Method, StatusCode};
use sha2::{Digest, Sha256};

use crate::{
    CacheBackend, CacheError, CacheResult,
    object::{
        Listed, ObjectCache, ObjectStore, ObjectWriter, Writer, element, elements, request_failure, status_failure,
        unescape,
    },
};

const NAME: &str = "s3";
const TIMEOUT: Duration = Duration::from_secs(30);

/// Where a bucket is and whose keys open it.
#[derive(Clone)]
pub struct S3Target {
    pub bucket: String,
    pub region: String,
    /// For a store other than AWS's; `https://s3.<region>.amazonaws.com` otherwise.
    pub endpoint: Option<String>,
    /// The bucket in the path rather than the host name.
    pub path_style: bool,
    pub credentials: AwsCredentials,
    pub prefix: String,
}

impl std::fmt::Debug for S3Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Target").field("bucket", &self.bucket).field("region", &self.region).finish_non_exhaustive()
    }
}

/// `max_bytes` is what housekeeping keeps it under; `max_age`, the longest any entry may live, by
/// which an entry is judged expired when a listing does not say (S3's listings carry no metadata).
pub fn s3_cache(target: &S3Target, max_bytes: u64, max_age: Duration) -> CacheResult<Arc<dyn CacheBackend>> {
    Ok(Arc::new(ObjectCache::new(S3Bucket::new(target)?, NAME, &target.prefix, max_bytes, max_age)))
}

/// Writes objects into an S3-compatible bucket, under `target.prefix`, kept until removed.
pub fn s3_writer(target: &S3Target) -> CacheResult<Arc<dyn ObjectWriter>> {
    Ok(Arc::new(Writer { store: S3Bucket::new(target)?, prefix: target.prefix.trim_matches('/').to_string() }))
}

pub(crate) struct S3Bucket {
    http: reqwest::Client,
    scheme: String,
    host: String,
    /// The path before an object's name: `/bucket` in the path style, empty otherwise.
    base_path: String,
    region: String,
    credentials: AwsCredentials,
}

/// The metadata name an entry's expiry is written under.
const EXPIRES: &str = "x-amz-meta-expires";

fn invalid(what: &str) -> CacheError {
    CacheError(format!("{NAME}: {what}"))
}

impl S3Bucket {
    fn new(target: &S3Target) -> CacheResult<Self> {
        if target.bucket.is_empty() || target.bucket.contains('/') {
            return Err(invalid("not a bucket name"));
        }
        let endpoint = target.endpoint.clone().unwrap_or_else(|| format!("https://s3.{}.amazonaws.com", target.region));
        let (scheme, host) =
            endpoint.trim_end_matches('/').split_once("://").ok_or_else(|| invalid("the endpoint is not a URL"))?;
        if host.is_empty() || host.contains('/') {
            return Err(invalid("the endpoint is a scheme and a host, without a path"));
        }
        let (host, base_path) = if target.path_style {
            (host.to_string(), format!("/{}", sigv4::uri_encode(&target.bucket, false)))
        } else {
            (format!("{}.{host}", target.bucket), String::new())
        };
        let http =
            reqwest::Client::builder().timeout(TIMEOUT).build().map_err(|e| request_failure(NAME, "setting up", e))?;
        Ok(Self {
            http,
            scheme: scheme.to_string(),
            host,
            base_path,
            region: target.region.clone(),
            credentials: target.credentials.clone(),
        })
    }

    /// The canonical path of an object, or of the bucket: each segment encoded once, as S3 wants.
    fn path(&self, object: Option<&str>) -> String {
        match object {
            Some(name) => format!("{}/{}", self.base_path, sigv4::uri_encode(name, true)),
            None if self.base_path.is_empty() => "/".to_string(),
            None => self.base_path.clone(),
        }
    }

    async fn send(
        &self,
        what: &str,
        method: Method,
        object: Option<&str>,
        query: &[(&str, &str)],
        extra: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> CacheResult<reqwest::Response> {
        let path = self.path(object);
        let mut pairs: Vec<(String, String)> =
            query.iter().map(|(k, v)| (sigv4::uri_encode(k, false), sigv4::uri_encode(v, false))).collect();
        pairs.sort();
        let canonical_query = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
        let (amz_date, _) = sigv4::amz_date(SystemTime::now());
        let mut headers = vec![
            ("host".to_string(), self.host.clone()),
            ("x-amz-content-sha256".to_string(), hex::encode(Sha256::digest(&body))),
            ("x-amz-date".to_string(), amz_date.clone()),
        ];
        if let Some(token) = &self.credentials.session_token {
            headers.push(("x-amz-security-token".to_string(), token.clone()));
        }
        headers.extend(extra);
        let signature = sigv4::compute(
            &SigningInput {
                method: method.as_str(),
                canonical_uri: &path,
                canonical_query: &canonical_query,
                headers: &headers,
                payload: &body,
                region: &self.region,
                service: "s3",
                amz_date: &amz_date,
            },
            &self.credentials,
        );
        let date = &amz_date[..8];
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{date}/{}/s3/aws4_request, SignedHeaders={}, Signature={}",
            self.credentials.access_key_id, self.region, signature.signed_headers, signature.signature
        );
        let query = if canonical_query.is_empty() { String::new() } else { format!("?{canonical_query}") };
        let url = format!("{}://{}{path}{query}", self.scheme, self.host);
        let mut request = self.http.request(method, url).header("authorization", authorization);
        for (name, value) in headers.into_iter().filter(|(n, _)| n != "host") {
            request = request.header(name, value);
        }
        request.body(body).send().await.map_err(|e| request_failure(NAME, what, e))
    }
}

#[async_trait]
impl ObjectStore for S3Bucket {
    async fn get(&self, name: &str) -> CacheResult<Option<(Vec<u8>, Option<u64>)>> {
        let response = self.send("reading", Method::GET, Some(name), &[], vec![], vec![]).await?;
        match response.status() {
            StatusCode::OK => {
                let expires =
                    response.headers().get(EXPIRES).and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok());
                let body = response.bytes().await.map_err(|e| request_failure(NAME, "reading", e))?;
                Ok(Some((body.to_vec(), expires)))
            }
            StatusCode::NOT_FOUND => Ok(None),
            status => Err(status_failure(NAME, "reading", status)),
        }
    }

    async fn put(&self, name: &str, body: Vec<u8>, expires_ms: Option<u64>) -> CacheResult<()> {
        let mut extra = vec![("content-type".to_string(), "application/octet-stream".to_string())];
        if let Some(expires_ms) = expires_ms {
            extra.push((EXPIRES.to_string(), expires_ms.to_string()));
        }
        let response = self.send("writing", Method::PUT, Some(name), &[], extra, body).await?;
        match response.status() {
            StatusCode::OK => Ok(()),
            status => Err(status_failure(NAME, "writing", status)),
        }
    }

    /// S3 answers a removal the same whether or not there was anything, so it is asked first.
    async fn delete(&self, name: &str) -> CacheResult<bool> {
        let there = self.send("checking", Method::HEAD, Some(name), &[], vec![], vec![]).await?;
        match there.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Ok(false),
            status => return Err(status_failure(NAME, "checking", status)),
        }
        let response = self.send("removing", Method::DELETE, Some(name), &[], vec![], vec![]).await?;
        match response.status() {
            StatusCode::NO_CONTENT | StatusCode::OK => Ok(true),
            status => Err(status_failure(NAME, "removing", status)),
        }
    }

    async fn list(&self, prefix: &str) -> CacheResult<Vec<Listed>> {
        let mut found = vec![];
        let mut token = String::new();
        loop {
            let mut query = vec![("list-type", "2"), ("prefix", prefix)];
            if !token.is_empty() {
                query.push(("continuation-token", token.as_str()));
            }
            let response = self.send("listing", Method::GET, None, &query, vec![], vec![]).await?;
            if response.status() != StatusCode::OK {
                return Err(status_failure(NAME, "listing", response.status()));
            }
            let xml = response.text().await.map_err(|e| request_failure(NAME, "listing", e))?;
            for object in elements(&xml, "Contents") {
                let Some(name) = element(object, "Key") else { continue };
                let modified_ms = element(object, "LastModified")
                    .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                    .map_or(0, |t| t.timestamp_millis().max(0) as u64);
                found.push(Listed {
                    name: unescape(name),
                    size: element(object, "Size").and_then(|s| s.parse().ok()).unwrap_or(0),
                    modified_ms,
                    expires_ms: None,
                });
            }
            match (element(&xml, "IsTruncated"), element(&xml, "NextContinuationToken")) {
                (Some("true"), Some(next)) if !next.is_empty() => token = unescape(next),
                _ => return Ok(found),
            }
        }
    }

    async fn ping(&self) -> CacheResult<()> {
        let response = self.send("reaching the bucket", Method::HEAD, None, &[], vec![], vec![]).await?;
        match response.status() {
            StatusCode::OK => Ok(()),
            status => Err(status_failure(NAME, "reaching the bucket", status)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(path_style: bool, endpoint: Option<&str>) -> S3Target {
        S3Target {
            bucket: "my-bucket".into(),
            region: "eu-west-1".into(),
            endpoint: endpoint.map(String::from),
            path_style,
            credentials: AwsCredentials {
                access_key_id: "AKID".into(),
                secret_access_key: "secret".into(),
                session_token: None,
            },
            prefix: String::new(),
        }
    }

    #[test]
    fn a_bucket_is_addressed_by_host_or_by_path() {
        let virtual_hosted = S3Bucket::new(&target(false, None)).unwrap();
        assert_eq!(virtual_hosted.host, "my-bucket.s3.eu-west-1.amazonaws.com");
        assert_eq!(virtual_hosted.path(Some("p/team-a/x")), "/p/team-a/x");
        assert_eq!(virtual_hosted.path(None), "/");
        let in_path = S3Bucket::new(&target(true, Some("http://127.0.0.1:7070"))).unwrap();
        assert_eq!((in_path.scheme.as_str(), in_path.host.as_str()), ("http", "127.0.0.1:7070"));
        assert_eq!(in_path.path(Some("p/team-a.sub-1/x")), "/my-bucket/p/team-a.sub-1/x");
        assert_eq!(in_path.path(None), "/my-bucket");
        assert!(S3Bucket::new(&target(true, Some("127.0.0.1:7070"))).is_err(), "no scheme");
        assert!(S3Bucket::new(&target(true, Some("http://host/path"))).is_err(), "a path");
    }
}
