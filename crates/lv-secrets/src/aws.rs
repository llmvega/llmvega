//! AWS Secrets Manager, through its JSON API signed with SigV4. Credentials come as for a Bedrock
//! deployment: given ones, the `AWS_*` variables, a shared profile, an assumed role, a web identity
//! or the instance's role.

use std::time::SystemTime;

use base64::Engine as _;
use lv_config::AwsSecretsManagerConfig;
use lv_providers::{
    Target,
    auth::{AwsAssumeRole, CredentialSource as _, static_aws_credentials},
    sigv4::{self, AwsCredentials},
};
use serde_json::{Value, json};

use crate::{credential_target, excerpt, transport};

pub(crate) struct Aws {
    config: AwsSecretsManagerConfig,
    target: Target,
    assumed: AwsAssumeRole,
    /// The service signed for and its host name: `secretsmanager`, or `kms`.
    service: &'static str,
    /// What precedes the action in `x-amz-target`.
    target_prefix: &'static str,
}

/// A version is an id (a UUID) or a staging label such as `AWSPREVIOUS`.
fn version_field(version: &str) -> &'static str {
    let looks_like_uuid = version.len() == 36 && version.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    if looks_like_uuid { "VersionId" } else { "VersionStage" }
}

impl Aws {
    pub(crate) fn new(config: AwsSecretsManagerConfig) -> Self {
        Self::for_service(config, "secretsmanager", "secretsmanager")
    }

    /// The same credentials and signing for another JSON API, such as KMS (`kms`, `TrentService`).
    pub(crate) fn for_service(
        config: AwsSecretsManagerConfig,
        service: &'static str,
        target_prefix: &'static str,
    ) -> Self {
        let target = credential_target("aws_secrets_manager", Some(config.region.clone()), &config.credentials);
        Self { config, target, assumed: AwsAssumeRole::default(), service, target_prefix }
    }

    fn endpoint(&self) -> String {
        self.config
            .endpoint
            .clone()
            .unwrap_or_else(|| format!("https://{}.{}.amazonaws.com", self.service, self.config.region))
            .trim_end_matches('/')
            .to_string()
    }

    pub(crate) async fn credentials(&self, http: &reqwest::Client) -> Result<AwsCredentials, String> {
        let resolved =
            self.assumed.resolve(http, &self.target).await.map_err(|e| format!("AWS credentials: {}", e.message))?;
        if let (Some(id), Some(secret)) = (resolved.get("aws_access_key_id"), resolved.get("aws_secret_access_key")) {
            return Ok(AwsCredentials {
                access_key_id: id.clone(),
                secret_access_key: secret.clone(),
                session_token: resolved.get("aws_session_token").cloned(),
            });
        }
        static_aws_credentials(&self.target).ok_or_else(|| {
            "no AWS credentials: set aws.credentials, the AWS_* variables or a profile, or run with a role".to_string()
        })
    }

    /// Calls one action. The answer is the error's type when AWS refused, with its message.
    pub(crate) async fn call(
        &self,
        http: &reqwest::Client,
        action: &str,
        body: &Value,
    ) -> Result<Result<Value, (String, String)>, String> {
        let creds = self.credentials(http).await?;
        let endpoint = self.endpoint();
        let rest = endpoint.split("://").nth(1).unwrap_or(&endpoint);
        let host = rest.split('/').next().unwrap_or_default();
        let prefix = rest.find('/').map(|at| &rest[at..]).unwrap_or("");
        let path = format!("{prefix}/");
        let payload = body.to_string();
        let signed = sigv4::sign_request(
            "POST",
            host,
            &path,
            "",
            payload.as_bytes(),
            &creds,
            &self.config.region,
            self.service,
            SystemTime::now(),
        );
        let mut rb = http
            .post(format!("{endpoint}/"))
            .header("content-type", "application/x-amz-json-1.1")
            .header("x-amz-target", format!("{}.{action}", self.target_prefix))
            .body(payload);
        for (name, value) in signed {
            rb = rb.header(name, value);
        }
        let resp = rb.send().await.map_err(transport)?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(Ok(v));
        }
        // `__type` may carry a namespace: `com.amazonaws...#ResourceNotFoundException`.
        let kind = v["__type"].as_str().map(|t| t.rsplit('#').next().unwrap_or(t).to_string());
        let message = v["message"].as_str().or(v["Message"].as_str()).map(String::from);
        match kind {
            Some(kind) => Ok(Err((kind, message.unwrap_or_default()))),
            None => Err(format!("AWS answered {status}: {}", excerpt(&text))),
        }
    }

    pub(crate) async fn read(
        &self,
        http: &reqwest::Client,
        name: &str,
        version: Option<&str>,
    ) -> Result<String, String> {
        let mut body = json!({"SecretId": name});
        if let Some(version) = version {
            body[version_field(version)] = json!(version);
        }
        let v = match self.call(http, "GetSecretValue", &body).await? {
            Ok(v) => v,
            Err((kind, _)) if kind == "ResourceNotFoundException" => {
                return Err("AWS Secrets Manager has no such secret (or version)".into());
            }
            Err((kind, message)) => return Err(format!("AWS Secrets Manager refused: {kind}: {message}")),
        };
        if let Some(text) = v["SecretString"].as_str() {
            return Ok(text.to_string());
        }
        let binary = v["SecretBinary"].as_str().ok_or_else(|| "the answer holds no secret".to_string())?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(binary)
            .map_err(|_| "the secret's binary value is not base64".to_string())?;
        String::from_utf8(bytes).map_err(|_| "the secret is binary, not text".to_string())
    }

    /// A new version of the secret, or the secret itself if there is none yet.
    pub(crate) async fn write(&self, http: &reqwest::Client, name: &str, value: &str) -> Result<(), String> {
        let put = json!({"SecretId": name, "SecretString": value});
        match self.call(http, "PutSecretValue", &put).await? {
            Ok(_) => Ok(()),
            Err((kind, _)) if kind == "ResourceNotFoundException" => {
                let create = json!({"Name": name, "SecretString": value});
                match self.call(http, "CreateSecret", &create).await? {
                    Ok(_) => Ok(()),
                    Err((kind, message)) => Err(format!("AWS Secrets Manager refused: {kind}: {message}")),
                }
            }
            Err((kind, message)) => Err(format!("AWS Secrets Manager refused: {kind}: {message}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_ids_or_labels() {
        assert_eq!(version_field("EXAMPLE1-90ab-cdef-fedc-ba987EXAMPLE"), "VersionStage");
        assert_eq!(version_field("a1b2c3d4-5678-90ab-cdef-111122223333"), "VersionId");
        assert_eq!(version_field("AWSPREVIOUS"), "VersionStage");
    }
}
