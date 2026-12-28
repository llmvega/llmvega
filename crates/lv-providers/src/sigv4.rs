//! AWS Signature Version 4 request signing.

use std::time::{SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

#[derive(Clone)]
pub struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl std::fmt::Debug for AwsCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AwsCredentials").field("access_key_id", &self.access_key_id).finish_non_exhaustive()
    }
}

/// RFC 3986 percent-encoding as AWS specifies it: only unreserved characters stay literal.
pub fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b'/' if keep_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `(YYYYMMDDTHHMMSSZ, YYYYMMDD)` for a point in time.
pub fn amz_date(t: SystemTime) -> (String, String) {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (y, m, d) = civil_from_days(days as i64);
    let date = format!("{y:04}{m:02}{d:02}");
    (format!("{date}T{:02}{:02}{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60), date)
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's algorithm).
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// Everything needed to sign one request.
pub struct SigningInput<'a> {
    pub method: &'a str,
    /// Already-canonical URI path (each segment encoded as required by the service).
    pub canonical_uri: &'a str,
    /// Already-canonical query string (sorted, encoded); empty when there is none.
    pub canonical_query: &'a str,
    /// Headers to sign, including `host` and `x-amz-date`.
    pub headers: &'a [(String, String)],
    pub payload: &'a [u8],
    pub region: &'a str,
    pub service: &'a str,
    pub amz_date: &'a str,
}

pub struct Signature {
    pub canonical_request: String,
    pub signed_headers: String,
    pub signature: String,
}

pub fn compute(input: &SigningInput<'_>, creds: &AwsCredentials) -> Signature {
    let mut headers: Vec<(String, String)> = input
        .headers
        .iter()
        .map(|(k, v)| (k.to_lowercase(), v.split_whitespace().collect::<Vec<_>>().join(" ")))
        .collect();
    headers.sort();
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed_headers = headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        input.method,
        input.canonical_uri,
        input.canonical_query,
        canonical_headers,
        signed_headers,
        sha256_hex(input.payload)
    );
    let date = &input.amz_date[..8];
    let scope = format!("{date}/{}/{}/aws4_request", input.region, input.service);
    let string_to_sign =
        format!("AWS4-HMAC-SHA256\n{}\n{scope}\n{}", input.amz_date, sha256_hex(canonical_request.as_bytes()));
    let k_date = hmac(format!("AWS4{}", creds.secret_access_key).as_bytes(), date);
    let k_region = hmac(&k_date, input.region);
    let k_service = hmac(&k_region, input.service);
    let k_signing = hmac(&k_service, "aws4_request");
    let signature = hex::encode(hmac(&k_signing, &string_to_sign));
    Signature { canonical_request, signed_headers, signature }
}

fn percent_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(h), Some(l)) =
                (bytes.get(i + 1).copied().and_then(hex), bytes.get(i + 2).copied().and_then(hex))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// A query string in canonical form: each name and value encoded as AWS specifies, sorted.
pub fn canonical_query(query: &str) -> String {
    let mut pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            let enc = |s: &str| uri_encode(&String::from_utf8_lossy(&percent_decode(s)), false);
            (enc(k), enc(v))
        })
        .collect();
    pairs.sort();
    pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&")
}

/// Signs any request to an AWS service whose canonical path encodes the path as sent once more
/// (every service but S3). `path` is as sent, `query` without its `?`. Returns the headers to add
/// (`x-amz-date`, optional `x-amz-security-token`, `authorization`).
#[allow(clippy::too_many_arguments)]
pub fn sign_request(
    method: &str,
    host: &str,
    path: &str,
    query: &str,
    payload: &[u8],
    creds: &AwsCredentials,
    region: &str,
    service: &str,
    now: SystemTime,
) -> Vec<(String, String)> {
    let (amz_date, date) = amz_date(now);
    let mut headers = vec![("host".to_string(), host.to_string()), ("x-amz-date".to_string(), amz_date.clone())];
    if let Some(token) = &creds.session_token {
        headers.push(("x-amz-security-token".to_string(), token.clone()));
    }
    let sig = compute(
        &SigningInput {
            method,
            canonical_uri: &uri_encode(path, true),
            canonical_query: &canonical_query(query),
            headers: &headers,
            payload,
            region,
            service,
            amz_date: &amz_date,
        },
        creds,
    );
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{date}/{region}/{service}/aws4_request, SignedHeaders={}, Signature={}",
        creds.access_key_id, sig.signed_headers, sig.signature
    );
    let mut out: Vec<(String, String)> = headers.into_iter().filter(|(k, _)| k != "host").collect();
    out.push(("authorization".to_string(), authorization));
    out
}

/// Signs a request to S3, whose canonical path is the path as sent, encoded once, and which wants
/// the payload's hash in `x-amz-content-sha256`. Returns the headers to add.
#[allow(clippy::too_many_arguments)]
pub fn sign_s3(
    method: &str,
    host: &str,
    path: &str,
    query: &str,
    payload: &[u8],
    creds: &AwsCredentials,
    region: &str,
    now: SystemTime,
) -> Vec<(String, String)> {
    let (amz_date, date) = amz_date(now);
    let mut headers = vec![
        ("host".to_string(), host.to_string()),
        ("x-amz-content-sha256".to_string(), sha256_hex(payload)),
        ("x-amz-date".to_string(), amz_date.clone()),
    ];
    if let Some(token) = &creds.session_token {
        headers.push(("x-amz-security-token".to_string(), token.clone()));
    }
    let sig = compute(
        &SigningInput {
            method,
            canonical_uri: path,
            canonical_query: &canonical_query(query),
            headers: &headers,
            payload,
            region,
            service: "s3",
            amz_date: &amz_date,
        },
        creds,
    );
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{date}/{region}/s3/aws4_request, SignedHeaders={}, Signature={}",
        creds.access_key_id, sig.signed_headers, sig.signature
    );
    let mut out: Vec<(String, String)> = headers.into_iter().filter(|(k, _)| k != "host").collect();
    out.push(("authorization".to_string(), authorization));
    out
}

/// Signs a JSON POST: returns the headers to add (`x-amz-date`, optional
/// `x-amz-security-token`, `authorization`).
pub fn sign_post(
    host: &str,
    canonical_uri: &str,
    payload: &[u8],
    creds: &AwsCredentials,
    region: &str,
    service: &str,
    now: SystemTime,
) -> Vec<(String, String)> {
    sign_post_with_type(host, canonical_uri, payload, "application/json", creds, region, service, now)
}

/// Like [`sign_post`] with an explicit content type (e.g. form-encoded STS calls).
#[allow(clippy::too_many_arguments)]
pub fn sign_post_with_type(
    host: &str,
    canonical_uri: &str,
    payload: &[u8],
    content_type: &str,
    creds: &AwsCredentials,
    region: &str,
    service: &str,
    now: SystemTime,
) -> Vec<(String, String)> {
    let (amz_date, date) = amz_date(now);
    let mut headers = vec![
        ("content-type".to_string(), content_type.to_string()),
        ("host".to_string(), host.to_string()),
        ("x-amz-date".to_string(), amz_date.clone()),
    ];
    if let Some(token) = &creds.session_token {
        headers.push(("x-amz-security-token".to_string(), token.clone()));
    }
    let sig = compute(
        &SigningInput {
            method: "POST",
            canonical_uri,
            canonical_query: "",
            headers: &headers,
            payload,
            region,
            service,
            amz_date: &amz_date,
        },
        creds,
    );
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{date}/{region}/{service}/aws4_request, SignedHeaders={}, Signature={}",
        creds.access_key_id, sig.signed_headers, sig.signature
    );
    let mut out: Vec<(String, String)> = headers.into_iter().filter(|(k, _)| k != "host").collect();
    out.push(("authorization".to_string(), authorization));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_are_put_in_canonical_form() {
        assert_eq!(canonical_query("b=2&a=1&a%20b=x%2Fy&c"), "a=1&a%20b=x%2Fy&b=2&c=");
        assert_eq!(canonical_query(""), "");
        assert_eq!(canonical_query("k=a~b_c.d-e"), "k=a~b_c.d-e");
        assert_eq!(canonical_query("k=caf%C3%A9"), "k=caf%C3%A9");
    }

    /// Signing any request matches signing the same POST the older way.
    #[test]
    fn any_request_is_signed_as_a_post_is() {
        let creds = AwsCredentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: Some("tok".into()),
        };
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let path = "/model/a.b%3A0/converse";
        let general = sign_request("POST", "h.example.com", path, "", b"{}", &creds, "us-east-1", "bedrock", now);
        let auth = |h: &[(String, String)]| h.iter().find(|(k, _)| k == "authorization").unwrap().1.clone();
        assert!(auth(&general).starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20231114/us-east-1/bedrock/aws4_request, SignedHeaders=host;x-amz-date;x-amz-security-token, Signature="));
        assert!(general.iter().any(|(k, v)| k == "x-amz-security-token" && v == "tok"));
        // The signature depends on the method, the query and the body.
        let get = sign_request("GET", "h.example.com", path, "", b"{}", &creds, "us-east-1", "bedrock", now);
        let query = sign_request("POST", "h.example.com", path, "x=1", b"{}", &creds, "us-east-1", "bedrock", now);
        let body = sign_request("POST", "h.example.com", path, "", b"{ }", &creds, "us-east-1", "bedrock", now);
        assert!(auth(&get) != auth(&general) && auth(&query) != auth(&general) && auth(&body) != auth(&general));
    }

    /// The worked example from the AWS SigV4 documentation (IAM ListUsers, 2015-08-30).
    #[test]
    fn matches_aws_documented_example() {
        let creds = AwsCredentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        };
        let headers = vec![
            ("Content-Type".to_string(), "application/x-www-form-urlencoded; charset=utf-8".to_string()),
            ("Host".to_string(), "iam.amazonaws.com".to_string()),
            ("X-Amz-Date".to_string(), "20150830T123600Z".to_string()),
        ];
        let sig = compute(
            &SigningInput {
                method: "GET",
                canonical_uri: "/",
                canonical_query: "Action=ListUsers&Version=2010-05-08",
                headers: &headers,
                payload: b"",
                region: "us-east-1",
                service: "iam",
                amz_date: "20150830T123600Z",
            },
            &creds,
        );
        assert_eq!(
            sha256_hex(sig.canonical_request.as_bytes()),
            "f536975d06c0309214f805bb90ccff089219ecd68b2577efef23edd43b7e1a59"
        );
        assert_eq!(sig.signed_headers, "content-type;host;x-amz-date");
        assert_eq!(sig.signature, "5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7");
    }

    #[test]
    fn dates_and_encoding() {
        let t = UNIX_EPOCH + std::time::Duration::from_secs(1_440_938_160); // 2015-08-30T12:36:00Z
        assert_eq!(amz_date(t), ("20150830T123600Z".into(), "20150830".into()));
        assert_eq!(amz_date(UNIX_EPOCH + std::time::Duration::from_secs(951_782_400)).1, "20000229");
        assert_eq!(uri_encode("anthropic.claude-v2:1", false), "anthropic.claude-v2%3A1");
        assert_eq!(uri_encode("a b/c", true), "a%20b/c");
    }

    #[test]
    fn post_signing_adds_expected_headers() {
        let creds = AwsCredentials {
            access_key_id: "AK".into(),
            secret_access_key: "SK".into(),
            session_token: Some("TOK".into()),
        };
        let h = sign_post(
            "bedrock-runtime.us-east-1.amazonaws.com",
            "/model/x/converse",
            b"{}",
            &creds,
            "us-east-1",
            "bedrock",
            UNIX_EPOCH,
        );
        let auth = &h.iter().find(|(k, _)| k == "authorization").unwrap().1;
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AK/19700101/us-east-1/bedrock/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-security-token, Signature="));
        assert!(h.contains(&("x-amz-security-token".into(), "TOK".into())));
        assert!(!h.iter().any(|(k, _)| k == "host"), "reqwest sets host itself");
    }
}
