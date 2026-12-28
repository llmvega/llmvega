//! Key management services: Google Cloud KMS and AWS KMS. They store nothing. A reference's name is
//! a ciphertext, and reading it decrypts it, so that a value such as a key-encryption key in
//! `secrets.keys` sits in the configuration only in a form the gateway cannot read without KMS.

use base64::Engine as _;
use lv_config::{AwsKmsConfig, AwsSecretsManagerConfig, GoogleKmsConfig, GoogleSecretManagerConfig};
use lv_providers::sigv4::uri_encode;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::{aws::Aws, excerpt, google::Google, transport};

/// The ciphertext a reference names, as standard base64: it may be written in either alphabet,
/// with or without padding.
pub(crate) fn ciphertext(name: &str) -> Result<String, String> {
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    let bytes = [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD]
        .iter()
        .find_map(|engine| engine.decode(name).ok())
        .filter(|b| !b.is_empty())
        .ok_or_else(|| "is not a base64 ciphertext".to_string())?;
    Ok(STANDARD.encode(bytes))
}

fn plaintext(encoded: &str) -> Result<String, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "the plaintext is not base64".to_string())?;
    String::from_utf8(bytes).map_err(|_| "the plaintext is binary, not text".to_string())
}

fn no_versions(version: Option<&str>) -> Result<(), String> {
    match version {
        Some(_) => Err("a ciphertext has no versions: the key version is inside it".into()),
        None => Ok(()),
    }
}

pub(crate) fn stores_nothing() -> String {
    "a key management service decrypts values written in the configuration; it stores no secrets".into()
}

pub(crate) struct GoogleKms {
    config: GoogleKmsConfig,
    /// For its credentials, which are found as for Google Secret Manager.
    google: Google,
}

impl GoogleKms {
    pub(crate) fn new(config: GoogleKmsConfig) -> Self {
        let google = Google::new(GoogleSecretManagerConfig {
            project: String::new(),
            endpoint: None,
            credentials: config.credentials.clone(),
        });
        Self { config, google }
    }

    pub(crate) async fn read(
        &self,
        http: &reqwest::Client,
        name: &str,
        version: Option<&str>,
    ) -> Result<String, String> {
        no_versions(version)?;
        let base = self.config.endpoint.as_deref().unwrap_or("https://cloudkms.googleapis.com").trim_end_matches('/');
        let url = format!("{base}/v1/{}:decrypt", uri_encode(&self.config.key, true));
        let resp = http
            .post(url)
            .bearer_auth(self.google.token(http).await?)
            .json(&json!({"ciphertext": ciphertext(name)?}))
            .send()
            .await
            .map_err(transport)?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(String::from))
                .unwrap_or_else(|| excerpt(&text));
            return Err(if status == StatusCode::BAD_REQUEST {
                format!("Google Cloud KMS cannot decrypt it with this key: {message}")
            } else {
                format!("Google Cloud KMS answered {status}: {message}")
            });
        }
        let v: Value = serde_json::from_str(&text).map_err(|_| "the answer is not JSON".to_string())?;
        plaintext(v["plaintext"].as_str().ok_or_else(|| "the answer holds no plaintext".to_string())?)
    }
}

pub(crate) struct AwsKms {
    key_id: Option<String>,
    aws: Aws,
}

impl AwsKms {
    pub(crate) fn new(config: AwsKmsConfig) -> Self {
        let aws = Aws::for_service(
            AwsSecretsManagerConfig {
                region: config.region,
                endpoint: config.endpoint,
                credentials: config.credentials,
            },
            "kms",
            "TrentService",
        );
        Self { key_id: config.key_id, aws }
    }

    pub(crate) async fn read(
        &self,
        http: &reqwest::Client,
        name: &str,
        version: Option<&str>,
    ) -> Result<String, String> {
        no_versions(version)?;
        let mut body = json!({"CiphertextBlob": ciphertext(name)?});
        if let Some(key) = &self.key_id {
            body["KeyId"] = json!(key);
        }
        match self.aws.call(http, "Decrypt", &body).await? {
            Ok(v) => plaintext(v["Plaintext"].as_str().ok_or_else(|| "the answer holds no plaintext".to_string())?),
            Err((kind, message)) => Err(format!("AWS KMS refused: {kind}: {message}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ciphertexts_come_in_either_alphabet() {
        let standard = base64::engine::general_purpose::STANDARD.encode([0xfb, 0xff, 0x01, 0x02]);
        assert_eq!(standard, "+/8BAg==");
        for written in ["+/8BAg==", "+/8BAg", "-_8BAg==", "-_8BAg"] {
            assert_eq!(ciphertext(written).unwrap(), standard, "{written}");
        }
        assert!(ciphertext("not base64!").is_err());
        assert!(ciphertext("").is_err());
    }
}
