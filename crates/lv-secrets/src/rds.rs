//! Signing in to Amazon RDS and Aurora with IAM: in place of a password, a token good for fifteen
//! minutes, made as AWS's SDKs make it (a SigV4 presigned `connect` request to `rds-db`). Credentials
//! come as for a Bedrock deployment.

use std::time::SystemTime;

use lv_config::{AwsSecretsManagerConfig, DatabaseAwsIam};
use lv_providers::sigv4::{self, AwsCredentials, SigningInput};

use crate::aws::Aws;

/// How long a token is good for: the most RDS allows.
const EXPIRES_SECS: u64 = 900;

/// Makes tokens for one database server and user.
pub struct RdsIam {
    aws: Aws,
    http: reqwest::Client,
    host: String,
    port: u16,
    user: String,
    region: String,
}

impl std::fmt::Debug for RdsIam {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RdsIam").field("host", &self.host).field("port", &self.port).field("user", &self.user).finish()
    }
}

impl RdsIam {
    /// For the server and user that `url` (a `postgres://` URL) names.
    pub fn new(iam: &DatabaseAwsIam, url: &str) -> Result<Self, String> {
        let parsed = reqwest::Url::parse(url).map_err(|_| "the database URL cannot be read".to_string())?;
        let host =
            parsed.host_str().filter(|h| !h.is_empty()).ok_or("IAM sign-in needs the database URL to name a host")?;
        let user = parsed.username();
        if user.is_empty() {
            return Err("IAM sign-in needs the database URL to name its user".into());
        }
        let config = AwsSecretsManagerConfig {
            region: iam.region.clone(),
            endpoint: None,
            credentials: iam.credentials.clone(),
        };
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("llmvega/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("cannot build an HTTP client: {e}"))?;
        Ok(Self {
            aws: Aws::for_service(config, "rds-db", ""),
            http,
            host: host.trim_matches(['[', ']']).to_string(),
            port: parsed.port().unwrap_or(5432),
            user: percent_decode(user),
            region: iam.region.clone(),
        })
    }

    /// A fresh token, from credentials resolved now.
    pub async fn token(&self) -> Result<String, String> {
        let creds = self.aws.credentials(&self.http).await?;
        Ok(auth_token(&self.host, self.port, &self.user, &self.region, &creds, SystemTime::now()))
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(b) = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The token for `user` on `host:port`: the presigned request without its scheme, as the password.
pub fn auth_token(host: &str, port: u16, user: &str, region: &str, creds: &AwsCredentials, now: SystemTime) -> String {
    let (amz_date, date) = sigv4::amz_date(now);
    let host_port = format!("{host}:{port}");
    let mut params: Vec<(&str, String)> = vec![
        ("Action", "connect".into()),
        ("DBUser", user.into()),
        ("X-Amz-Algorithm", "AWS4-HMAC-SHA256".into()),
        ("X-Amz-Credential", format!("{}/{date}/{region}/rds-db/aws4_request", creds.access_key_id)),
        ("X-Amz-Date", amz_date.clone()),
        ("X-Amz-Expires", EXPIRES_SECS.to_string()),
        ("X-Amz-SignedHeaders", "host".into()),
    ];
    if let Some(token) = &creds.session_token {
        params.push(("X-Amz-Security-Token", token.clone()));
    }
    let mut encoded: Vec<(String, String)> =
        params.iter().map(|(k, v)| (sigv4::uri_encode(k, false), sigv4::uri_encode(v, false))).collect();
    encoded.sort();
    let query = encoded.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
    let signature = sigv4::compute(
        &SigningInput {
            method: "GET",
            canonical_uri: "/",
            canonical_query: &query,
            headers: &[("host".to_string(), host_port.clone())],
            payload: b"",
            region,
            service: "rds-db",
            amz_date: &amz_date,
        },
        creds,
    )
    .signature;
    format!("{host_port}/?{query}&X-Amz-Signature={signature}")
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    fn creds(session: Option<&str>) -> AwsCredentials {
        AwsCredentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: session.map(Into::into),
        }
    }

    #[test]
    fn a_token_is_a_presigned_connect_request() {
        // 2015-08-30T12:36:00Z, the date of AWS's own SigV4 examples.
        let now = UNIX_EPOCH + Duration::from_secs(1_440_938_160);
        let token = auth_token("db.example.us-east-1.rds.amazonaws.com", 5432, "app", "us-east-1", &creds(None), now);
        // The expected value was computed apart from this crate, by a separate implementation of AWS's
        // SigV4 query-string signing steps, so a change here is a change in the token.
        assert_eq!(token, include_str!("rds_token_vector.txt").trim());
        assert!(!token.starts_with("https://"), "the token has no scheme");

        let with_session = auth_token("h", 5432, "app", "us-east-1", &creds(Some("tok+/=")), now);
        assert!(with_session.contains("&X-Amz-Security-Token=tok%2B%2F%3D&"), "{with_session}");
        assert!(with_session.starts_with("h:5432/?Action=connect&DBUser=app&X-Amz-Algorithm=AWS4-HMAC-SHA256"));
    }

    #[test]
    fn the_url_names_the_server_and_user() {
        let iam = DatabaseAwsIam { region: "eu-west-1".into(), credentials: Default::default() };
        let r = RdsIam::new(&iam, "postgres://app%40corp@db.internal:6543/llmvega?sslmode=require").unwrap();
        assert_eq!((r.host.as_str(), r.port, r.user.as_str()), ("db.internal", 6543, "app@corp"));
        let r = RdsIam::new(&iam, "postgres://app@db.internal/llmvega").unwrap();
        assert_eq!(r.port, 5432);
        assert!(RdsIam::new(&iam, "postgres://db.internal/llmvega").unwrap_err().contains("user"));
        assert!(RdsIam::new(&iam, "not a url").is_err());
    }
}
