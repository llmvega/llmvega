//! Azure Blob Storage, signed with the account's shared key or given a shared access signature.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use hmac::{Hmac, Mac};
use reqwest::{Method, StatusCode, Url};
use sha2::Sha256;

use crate::{
    CacheBackend, CacheResult,
    object::{
        Listed, ObjectCache, ObjectStore, ObjectWriter, Writer, element, elements, request_failure, status_failure,
        unescape,
    },
};

const NAME: &str = "azure";
const VERSION: &str = "2021-08-06";
const TIMEOUT: Duration = Duration::from_secs(30);
/// Names a listing gives at a time; the rest follow page by page.
const PAGE: &str = "1000";

/// Where a container is and how to be let in.
#[derive(Clone)]
pub struct AzureTarget {
    pub account: String,
    pub container: String,
    /// `https://<account>.blob.core.windows.net` unless given, as for another cloud or an emulator.
    pub endpoint: Option<String>,
    pub auth: AzureAuth,
    pub prefix: String,
}

#[derive(Clone)]
pub enum AzureAuth {
    /// The account key, base64 as the portal gives it.
    SharedKey(String),
    /// A shared access signature's query string, without the `?`.
    Sas(String),
}

impl std::fmt::Debug for AzureTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AzureTarget")
            .field("account", &self.account)
            .field("container", &self.container)
            .finish_non_exhaustive()
    }
}

pub(crate) struct AzureBlob {
    http: reqwest::Client,
    /// The container's URL, without a trailing slash.
    base: Url,
    account: String,
    key: Option<Vec<u8>>,
    sas: Option<Vec<(String, String)>>,
}

/// A cache in an Azure Blob Storage container.
/// `max_bytes` is what housekeeping keeps it under; `max_age`, the longest any entry may live.
pub fn azure_cache(target: &AzureTarget, max_bytes: u64, max_age: Duration) -> CacheResult<Arc<dyn CacheBackend>> {
    Ok(Arc::new(ObjectCache::new(AzureBlob::new(target)?, NAME, &target.prefix, max_bytes, max_age)))
}

/// Writes objects into an Azure Blob Storage container, under `target.prefix`, kept until removed.
pub fn azure_writer(target: &AzureTarget) -> CacheResult<Arc<dyn ObjectWriter>> {
    Ok(Arc::new(Writer { store: AzureBlob::new(target)?, prefix: target.prefix.trim_matches('/').to_string() }))
}

/// Creates the container unless it is there already, for setting up and for tests.
pub async fn azure_create_container(target: &AzureTarget) -> CacheResult<()> {
    let blob = AzureBlob::new(target)?;
    let url = blob.url(None, &[("restype", "container")]);
    let response = blob.send("creating the container", Method::PUT, url, vec![], vec![]).await?;
    match response.status() {
        StatusCode::CREATED | StatusCode::CONFLICT => Ok(()),
        status => Err(status_failure(NAME, "creating the container", status)),
    }
}

fn invalid(what: &str) -> crate::CacheError {
    crate::CacheError(format!("{NAME}: {what}"))
}

impl AzureBlob {
    fn new(target: &AzureTarget) -> CacheResult<Self> {
        let endpoint =
            target.endpoint.clone().unwrap_or_else(|| format!("https://{}.blob.core.windows.net", target.account));
        let base = Url::parse(&format!("{}/{}", endpoint.trim_end_matches('/'), target.container))
            .map_err(|_| invalid("the endpoint is not a URL"))?;
        let (key, sas) = match &target.auth {
            AzureAuth::SharedKey(key) => {
                (Some(BASE64.decode(key.trim()).map_err(|_| invalid("the access key is not base64"))?), None)
            }
            AzureAuth::Sas(token) => {
                let parsed = Url::parse(&format!("http://sas/?{}", token.trim_start_matches('?')))
                    .map_err(|_| invalid("the shared access signature is not a query string"))?;
                (None, Some(parsed.query_pairs().into_owned().collect()))
            }
        };
        let http =
            reqwest::Client::builder().timeout(TIMEOUT).build().map_err(|e| request_failure(NAME, "setting up", e))?;
        Ok(Self { http, base, account: target.account.clone(), key, sas })
    }

    fn url(&self, blob: Option<&str>, query: &[(&str, &str)]) -> Url {
        let mut url = self.base.clone();
        if let Some(blob) = blob {
            url.path_segments_mut().expect("an http URL has a path").extend(blob.split('/'));
        }
        {
            let mut pairs = url.query_pairs_mut();
            for (name, value) in query {
                pairs.append_pair(name, value);
            }
            for (name, value) in self.sas.iter().flatten() {
                pairs.append_pair(name, value);
            }
        }
        if url.query() == Some("") {
            url.set_query(None);
        }
        url
    }

    /// The shared key signature, as the service builds it for checking.
    /// See "Authorize with Shared Key" in the Azure Storage REST documentation.
    fn sign(&self, key: &[u8], method: &Method, url: &Url, headers: &[(&str, String)], length: usize) -> String {
        let header =
            |name: &str| headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map_or("", |(_, v)| v.as_str());
        let mut ms: Vec<(String, &str)> = headers
            .iter()
            .filter(|(n, _)| n.to_ascii_lowercase().starts_with("x-ms-"))
            .map(|(n, v)| (n.to_ascii_lowercase(), v.trim()))
            .collect();
        ms.sort();
        let canonical_headers: String = ms.iter().map(|(n, v)| format!("{n}:{v}\n")).collect();
        let mut query: Vec<(String, String)> =
            url.query_pairs().map(|(k, v)| (k.to_ascii_lowercase(), v.into_owned())).collect();
        query.sort();
        let mut resource = format!("/{}{}", self.account, url.path());
        for (name, value) in query {
            resource.push_str(&format!("\n{name}:{value}"));
        }
        let length = if length == 0 { String::new() } else { length.to_string() };
        let to_sign = format!(
            "{method}\n{}\n{}\n{length}\n{}\n{}\n\n{}\n{}\n{}\n{}\n{}\n{canonical_headers}{resource}",
            header("content-encoding"),
            header("content-language"),
            header("content-md5"),
            header("content-type"),
            header("if-modified-since"),
            header("if-match"),
            header("if-none-match"),
            header("if-unmodified-since"),
            header("range"),
        );
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key");
        mac.update(to_sign.as_bytes());
        BASE64.encode(mac.finalize().into_bytes())
    }

    async fn send(
        &self,
        what: &str,
        method: Method,
        url: Url,
        mut headers: Vec<(&str, String)>,
        body: Vec<u8>,
    ) -> CacheResult<reqwest::Response> {
        headers.push(("x-ms-date", chrono::Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string()));
        headers.push(("x-ms-version", VERSION.to_string()));
        let mut request = self.http.request(method.clone(), url.clone());
        if let Some(key) = &self.key {
            let signature = self.sign(key, &method, &url, &headers, body.len());
            request = request.header("authorization", format!("SharedKey {}:{signature}", self.account));
        }
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if method == Method::PUT {
            // The service wants it even for nothing, which is not always sent unasked.
            request = request.header("content-length", body.len());
        }
        request.body(body).send().await.map_err(|e| request_failure(NAME, what, e))
    }
}

/// The metadata name an entry's expiry is written under.
const EXPIRES: &str = "x-ms-meta-expires";

#[async_trait]
impl ObjectStore for AzureBlob {
    async fn get(&self, name: &str) -> CacheResult<Option<(Vec<u8>, Option<u64>)>> {
        let response = self.send("reading", Method::GET, self.url(Some(name), &[]), vec![], vec![]).await?;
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
        let mut headers =
            vec![("content-type", "application/octet-stream".to_string()), ("x-ms-blob-type", "BlockBlob".to_string())];
        if let Some(expires_ms) = expires_ms {
            headers.push((EXPIRES, expires_ms.to_string()));
        }
        let response = self.send("writing", Method::PUT, self.url(Some(name), &[]), headers, body).await?;
        match response.status() {
            StatusCode::CREATED | StatusCode::OK => Ok(()),
            status => Err(status_failure(NAME, "writing", status)),
        }
    }

    async fn delete(&self, name: &str) -> CacheResult<bool> {
        let response = self.send("removing", Method::DELETE, self.url(Some(name), &[]), vec![], vec![]).await?;
        match response.status() {
            StatusCode::ACCEPTED | StatusCode::OK => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            status => Err(status_failure(NAME, "removing", status)),
        }
    }

    async fn list(&self, prefix: &str) -> CacheResult<Vec<Listed>> {
        let mut found = vec![];
        let mut marker = String::new();
        loop {
            let mut query = vec![
                ("restype", "container"),
                ("comp", "list"),
                ("prefix", prefix),
                ("include", "metadata"),
                ("maxresults", PAGE),
            ];
            if !marker.is_empty() {
                query.push(("marker", marker.as_str()));
            }
            let url = self.url(None, &query);
            let response = self.send("listing", Method::GET, url, vec![], vec![]).await?;
            if response.status() != StatusCode::OK {
                return Err(status_failure(NAME, "listing", response.status()));
            }
            let xml = response.text().await.map_err(|e| request_failure(NAME, "listing", e))?;
            for blob in elements(&xml, "Blob") {
                let Some(name) = element(blob, "Name") else { continue };
                let modified_ms = element(blob, "Last-Modified")
                    .and_then(|t| chrono::DateTime::parse_from_rfc2822(t).ok())
                    .map_or(0, |t| t.timestamp_millis().max(0) as u64);
                found.push(Listed {
                    name: unescape(name),
                    size: element(blob, "Content-Length").and_then(|s| s.parse().ok()).unwrap_or(0),
                    modified_ms,
                    expires_ms: element(blob, "expires").and_then(|e| e.parse().ok()),
                });
            }
            match element(&xml, "NextMarker") {
                Some(next) if !next.is_empty() => marker = unescape(next),
                _ => return Ok(found),
            }
        }
    }

    async fn ping(&self) -> CacheResult<()> {
        let url = self.url(None, &[("restype", "container")]);
        let response = self.send("reaching the container", Method::GET, url, vec![], vec![]).await?;
        match response.status() {
            StatusCode::OK => Ok(()),
            status => Err(status_failure(NAME, "reaching the container", status)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worked example's form: what is signed covers the method, the x-ms headers in order, and the
    /// resource with its query, and a change to any of them changes the signature.
    #[test]
    fn the_signature_covers_what_it_must() {
        let target = AzureTarget {
            account: "acct".into(),
            container: "c".into(),
            endpoint: None,
            auth: AzureAuth::SharedKey(BASE64.encode(b"secret")),
            prefix: String::new(),
        };
        let blob = AzureBlob::new(&target).unwrap();
        let key = blob.key.clone().unwrap();
        let url = blob.url(Some("p/team-a/x"), &[]);
        assert_eq!(url.as_str(), "https://acct.blob.core.windows.net/c/p/team-a/x");
        let headers = vec![("x-ms-date", "d".to_string()), ("x-ms-version", VERSION.to_string())];
        let one = blob.sign(&key, &Method::GET, &url, &headers, 0);
        assert_eq!(one, blob.sign(&key, &Method::GET, &url, &headers, 0));
        assert_ne!(one, blob.sign(&key, &Method::DELETE, &url, &headers, 0));
        assert_ne!(one, blob.sign(&key, &Method::GET, &blob.url(Some("p/team-b/x"), &[]), &headers, 0));
        let later = vec![("x-ms-date", "e".to_string()), ("x-ms-version", VERSION.to_string())];
        assert_ne!(one, blob.sign(&key, &Method::GET, &url, &later, 0));
        assert_ne!(one, blob.sign(&key, &Method::GET, &blob.url(Some("p/team-a/x"), &[("comp", "list")]), &headers, 0));
        assert_ne!(one, blob.sign(&key, &Method::GET, &url, &headers, 5));
    }

    #[test]
    fn a_shared_access_signature_rides_on_every_url() {
        let target = AzureTarget {
            account: "acct".into(),
            container: "c".into(),
            endpoint: Some("http://127.0.0.1:10000/acct".into()),
            auth: AzureAuth::Sas("sv=2021&sig=abc%2Bdef".into()),
            prefix: String::new(),
        };
        let blob = AzureBlob::new(&target).unwrap();
        let url = blob.url(Some("p/k"), &[("comp", "list")]);
        assert!(url.as_str().starts_with("http://127.0.0.1:10000/acct/c/p/k?comp=list&sv=2021&sig="), "{url}");
        assert!(url.query_pairs().any(|(k, v)| k == "sig" && v == "abc+def"));
    }
}
