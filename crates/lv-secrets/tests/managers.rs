//! Each secret manager against a mock of its API: reading versions and fields, every way of signing
//! in, writing, reading again in the background, and keeping a value when a manager fails.

use std::time::Duration;

use lv_config::{SecretManagerConfig, SecretRef};
use lv_mock_provider::MockProvider;
use lv_providers::{SecretLookup, sigv4};
use lv_secrets::Managers;

fn manager(yaml: &str) -> SecretManagerConfig {
    lv_config::yaml::from_str_into(yaml).unwrap()
}

fn r(text: &str) -> SecretRef {
    SecretRef::parse(text).unwrap()
}

async fn mock() -> MockProvider {
    MockProvider::start("unused").await
}

#[tokio::test]
async fn vault_gives_versions_and_fields_with_a_token() {
    let mock = mock().await;
    let base = format!("http://{}/vault", mock.addr);
    mock.state.put_secret("vault:secret/llm/openai", r#"{"key":"sk-one","org":"org-1"}"#);
    mock.state.put_secret("vault:secret/llm/openai", r#"{"key":"sk-two","org":"org-2"}"#);
    mock.state.put_secret("vault:secret/llm/single", r#"{"token":"only-one"}"#);
    let config = manager(&format!(
        "{{name: v, kind: hashicorp_vault, vault: {{address: \"{base}\", namespace: team-a, token: mock-root}}}}"
    ));
    let managers = Managers::new(&[config]).unwrap();
    let wanted = [
        r("secret:v:llm/openai#key"),
        r("secret:v:llm/openai#org"),
        r("secret:v:llm/openai@1#key"),
        r("secret:v:llm/single"),
    ];
    let values = managers.read_all(&wanted).await.unwrap();
    assert_eq!(values[&wanted[0]], "sk-two", "the latest version");
    assert_eq!(values[&wanted[1]], "org-2");
    assert_eq!(values[&wanted[2]], "sk-one", "a version asked for");
    assert_eq!(values[&wanted[3]], "only-one", "a secret with one field needs none named");

    // Two fields of one version were one read.
    let reads: Vec<_> = mock.state.requests().into_iter().filter(|q| q.path.starts_with("/vault/read/")).collect();
    assert_eq!(reads.len(), 3, "{reads:?}");
    assert!(
        reads.iter().all(|q| q.headers["x-vault-token"] == "mock-root" && q.headers["x-vault-namespace"] == "team-a")
    );

    // Several fields and none named is a mistake to say, without the values.
    let err = managers.value(&r("secret:v:llm/openai")).await.unwrap_err();
    assert!(err.message.contains("2 fields") && !err.message.contains("sk-"), "{}", err.message);
    let err = managers.read_all(&[r("secret:v:llm/missing"), r("secret:v:llm/openai#nope")]).await.unwrap_err();
    assert!(err.contains("llm/missing") && err.contains("no such secret"), "{err}");
    assert!(err.contains("no field `nope`") && !err.contains("sk-"), "{err}");
}

#[tokio::test]
async fn vault_signs_in_with_approle_once_and_again_when_its_token_is_revoked() {
    let mock = mock().await;
    let base = format!("http://{}/vault", mock.addr);
    mock.state.put_secret("vault:secret/a", r#"{"value":"first"}"#);
    mock.state.put_secret("vault:secret/b", r#"{"value":"second"}"#);
    let config = manager(&format!(
        "{{name: v, kind: hashicorp_vault, vault: {{address: \"{base}\", approle: {{role_id: mock-role, secret_id: mock-secret-id}}}}}}"
    ));
    let managers = Managers::new(&[config]).unwrap();
    assert_eq!(managers.value(&r("secret:v:a")).await.unwrap(), "first");
    assert_eq!(managers.value(&r("secret:v:b")).await.unwrap(), "second");
    assert_eq!(mock.state.tokens_issued.load(std::sync::atomic::Ordering::SeqCst), 1, "one sign-in for both");

    mock.state.revoke_vault_logins();
    managers.write("v", "c", "third").await.unwrap();
    assert_eq!(mock.state.tokens_issued.load(std::sync::atomic::Ordering::SeqCst), 2, "signed in again once refused");
    assert_eq!(mock.state.secret_versions("vault:secret/c"), [r#"{"value":"third"}"#]);

    let wrong = manager(&format!(
        "{{name: w, kind: hashicorp_vault, vault: {{address: \"{base}\", approle: {{role_id: mock-role, secret_id: wrong}}}}}}"
    ));
    let err = Managers::new(&[wrong]).unwrap().value(&r("secret:w:a")).await.unwrap_err();
    assert!(
        err.message.contains("signing in to Vault failed") && err.message.contains("invalid role"),
        "{}",
        err.message
    );
}

#[tokio::test]
async fn vault_signs_in_with_kubernetes_and_reads_and_writes_version_1() {
    let mock = mock().await;
    let base = format!("http://{}/vault", mock.addr);
    let jwt = std::env::temp_dir().join(format!("lv-secrets-jwt-{}", std::process::id()));
    std::fs::write(&jwt, "mock-jwt\n").unwrap();
    mock.state.put_secret("vault:kv1/app/db", r#"{"password":"pw-1"}"#);
    let config = manager(&format!(
        "{{name: k, kind: hashicorp_vault, vault: {{address: \"{base}\", mount: kv1, kv_version: 1, kubernetes: {{role: mock-role, jwt_file: \"{}\"}}}}}}",
        jwt.display()
    ));
    let managers = Managers::new(&[config]).unwrap();
    assert_eq!(managers.value(&r("secret:k:app/db")).await.unwrap(), "pw-1");
    let err = managers.value(&r("secret:k:app/db@2")).await.unwrap_err();
    assert!(err.message.contains("keeps no versions"), "{}", err.message);
    managers.write("k", "app/new", "made").await.unwrap();
    assert_eq!(mock.state.secret_versions("vault:kv1/app/new"), [r#"{"value":"made"}"#]);
    std::fs::remove_file(jwt).ok();
}

#[tokio::test]
async fn aws_secrets_manager_is_called_signed_and_reads_versions_and_labels() {
    let mock = mock().await;
    mock.state.put_secret("aws:prod/openai", "sk-old");
    mock.state.put_secret("aws:prod/openai", r#"{"api_key":"sk-new"}"#);
    let config = manager(&format!(
        "{{name: a, kind: aws_secrets_manager, aws: {{region: eu-west-1, endpoint: \"http://{}/aws-sm\", credentials: {{aws_access_key_id: MOCKAKID, aws_secret_access_key: mock-secret}}}}}}",
        mock.addr
    ));
    let managers = Managers::new(&[config]).unwrap();
    assert_eq!(managers.value(&r("secret:a:prod/openai#api_key")).await.unwrap(), "sk-new");
    assert_eq!(managers.value(&r("secret:a:prod/openai@AWSPREVIOUS")).await.unwrap(), "sk-old");
    let first = "00000000-0000-0000-0000-000000000001";
    assert_eq!(managers.value(&r(&format!("secret:a:prod/openai@{first}"))).await.unwrap(), "sk-old");
    let err = managers.value(&r("secret:a:prod/none")).await.unwrap_err();
    assert!(err.message.contains("no such secret"), "{}", err.message);

    // The signature is AWS's, over the path under the endpoint's own prefix.
    let got = mock.state.requests().into_iter().find(|q| q.path == "/aws/secretsmanager").unwrap();
    assert_eq!(got.headers["x-amz-target"], "secretsmanager.GetSecretValue");
    assert_eq!(got.headers["content-type"], "application/x-amz-json-1.1");
    let date = got.headers["x-amz-date"].clone();
    let creds = sigv4::AwsCredentials {
        access_key_id: "MOCKAKID".into(),
        secret_access_key: "mock-secret".into(),
        session_token: None,
    };
    let payload = got.body.to_string();
    let expected = sigv4::compute(
        &sigv4::SigningInput {
            method: "POST",
            canonical_uri: "/aws-sm/",
            canonical_query: "",
            headers: &[("host".to_string(), mock.addr.to_string()), ("x-amz-date".to_string(), date.clone())],
            payload: payload.as_bytes(),
            region: "eu-west-1",
            service: "secretsmanager",
            amz_date: &date,
        },
        &creds,
    );
    assert!(got.headers["authorization"].ends_with(&format!("Signature={}", expected.signature)));

    // Writing makes the secret the first time, and adds a version after.
    managers.write("a", "llmvega/keys/k1", "sk-lv-1").await.unwrap();
    managers.write("a", "llmvega/keys/k1", "sk-lv-2").await.unwrap();
    assert_eq!(mock.state.secret_versions("aws:llmvega/keys/k1"), ["sk-lv-1", "sk-lv-2"]);
    let actions: Vec<String> = mock
        .state
        .requests()
        .into_iter()
        .filter(|q| q.path == "/aws/secretsmanager")
        .map(|q| q.headers["x-amz-target"].clone())
        .skip(4)
        .collect();
    assert_eq!(
        actions,
        ["secretsmanager.PutSecretValue", "secretsmanager.CreateSecret", "secretsmanager.PutSecretValue"]
    );

    let unsigned = manager(&format!(
        "{{name: b, kind: aws_secrets_manager, aws: {{region: eu-west-1, endpoint: \"http://{}/aws-sm\", credentials: {{aws_access_key_id: OTHER, aws_secret_access_key: x}}}}}}",
        mock.addr
    ));
    let err = Managers::new(&[unsigned]).unwrap().value(&r("secret:b:prod/openai")).await.unwrap_err();
    assert!(err.message.contains("UnrecognizedClientException"), "{}", err.message);
}

#[tokio::test]
async fn google_secret_manager_reads_versions_and_creates_secrets_to_write() {
    let mock = mock().await;
    mock.state.put_secret("google:proj-1/openai", "g-one");
    mock.state.put_secret("google:proj-1/openai", "g-two");
    let config = manager(&format!(
        "{{name: g, kind: google_secret_manager, google: {{project: proj-1, endpoint: \"http://{}/gsm\", credentials: {{access_token: mock-google-token}}}}}}",
        mock.addr
    ));
    let managers = Managers::new(&[config]).unwrap();
    assert_eq!(managers.value(&r("secret:g:openai")).await.unwrap(), "g-two");
    assert_eq!(managers.value(&r("secret:g:openai@1")).await.unwrap(), "g-one");
    assert_eq!(managers.value(&r("secret:g:projects/proj-1/secrets/openai")).await.unwrap(), "g-two");
    let err = managers.value(&r("secret:g:nothing")).await.unwrap_err();
    assert!(err.message.contains("no such secret"), "{}", err.message);

    managers.write("g", "llmvega-key-1", "made").await.unwrap();
    managers.write("g", "llmvega-key-1", "again").await.unwrap();
    assert_eq!(mock.state.secret_versions("google:proj-1/llmvega-key-1"), ["made", "again"]);

    let wrong = manager(&format!(
        "{{name: h, kind: google_secret_manager, google: {{project: proj-1, endpoint: \"http://{}/gsm\", credentials: {{access_token: nope}}}}}}",
        mock.addr
    ));
    let err = Managers::new(&[wrong]).unwrap().value(&r("secret:h:openai")).await.unwrap_err();
    assert!(err.message.contains("401") && err.message.contains("invalid authentication"), "{}", err.message);
}

#[tokio::test]
async fn azure_key_vault_signs_in_with_a_client_secret_or_a_managed_identity() {
    let mock = mock().await;
    mock.state.put_secret("azure:openai-key", "az-one");
    mock.state.put_secret("azure:openai-key", "az-two");
    let base = format!("http://{}", mock.addr);
    let config = manager(&format!(
        "{{name: z, kind: azure_key_vault, azure: {{vault_url: \"{base}/kv\", credentials: {{azure_tenant_id: t1, azure_client_id: mock-client, azure_client_secret: mock-secret, azure_authority_host: \"{base}/kv-login\"}}}}}}"
    ));
    let managers = Managers::new(&[config]).unwrap();
    assert_eq!(managers.value(&r("secret:z:openai-key")).await.unwrap(), "az-two");
    assert_eq!(managers.value(&r("secret:z:openai-key@v1")).await.unwrap(), "az-one");
    managers.write("z", "llmvega-key", "az-made").await.unwrap();
    assert_eq!(mock.state.secret_versions("azure:llmvega-key"), ["az-made"]);
    assert_eq!(mock.state.tokens_issued.load(std::sync::atomic::Ordering::SeqCst), 1, "one token for all three");

    let identity = manager(&format!(
        "{{name: m, kind: azure_key_vault, azure: {{vault_url: \"{base}/kv\", credentials: {{azure_imds_endpoint: \"{base}/kv-imds\", azure_managed_identity_client_id: mi-1}}}}}}"
    ));
    let managers = Managers::new(&[identity]).unwrap();
    assert_eq!(managers.value(&r("secret:m:openai-key")).await.unwrap(), "az-two");
    let imds = mock.state.requests().into_iter().find(|q| q.path == "/kv-imds").unwrap();
    assert_eq!(imds.headers["metadata"], "true");

    let wrong = manager(&format!(
        "{{name: w, kind: azure_key_vault, azure: {{vault_url: \"{base}/kv\", credentials: {{azure_tenant_id: t1, azure_client_id: mock-client, azure_client_secret: wrong, azure_authority_host: \"{base}/kv-login\"}}}}}}"
    ));
    let err = Managers::new(&[wrong]).unwrap().value(&r("secret:w:openai-key")).await.unwrap_err();
    assert!(err.message.contains("Invalid client secret") && !err.message.contains("wrong"), "{}", err.message);
}

#[tokio::test]
async fn values_are_read_again_in_the_background_and_kept_when_the_manager_fails() {
    let mock = mock().await;
    let base = format!("http://{}/vault", mock.addr);
    mock.state.put_secret("vault:secret/llm/key", r#"{"value":"sk-first"}"#);
    // Below what the configuration allows, to keep the test short.
    let config = manager(&format!(
        "{{name: v, kind: hashicorp_vault, refresh_secs: 1, vault: {{address: \"{base}\", token: mock-root}}}}"
    ));
    let managers = Managers::new(&[config]).unwrap();
    let text = "Bearer ${secret:v:llm/key}";
    assert_eq!(managers.expand(text).await.unwrap(), "Bearer sk-first");

    mock.state.put_secret("vault:secret/llm/key", r#"{"value":"sk-second"}"#);
    assert_eq!(managers.expand(text).await.unwrap(), "Bearer sk-first", "fresh enough still");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(managers.expand(text).await.unwrap(), "Bearer sk-first", "a stale value is used while it is read again");
    let mut seen = String::new();
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        seen = managers.expand(text).await.unwrap();
        if seen.ends_with("sk-second") {
            break;
        }
    }
    assert_eq!(seen, "Bearer sk-second", "the new value arrives without a restart");

    // The manager loses the secret: the value in hand stays in use.
    mock.state.delete_secret("vault:secret/llm/key");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    for _ in 0..10 {
        assert_eq!(managers.expand(text).await.unwrap(), "Bearer sk-second");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Something never read, from a manager that cannot give it, is an error saying so.
    let err = managers.expand("${secret:v:llm/other}").await.unwrap_err();
    assert_eq!(err.kind, lv_types::ErrorKind::ServiceUnavailable);
    assert!(err.message.contains("llm/other"), "{}", err.message);
}

#[tokio::test]
async fn names_cannot_reach_outside_the_secrets() {
    let mock = mock().await;
    let base = format!("http://{}/vault", mock.addr);
    let config =
        manager(&format!("{{name: v, kind: hashicorp_vault, vault: {{address: \"{base}\", token: mock-root}}}}"));
    let managers = Managers::new(&[config]).unwrap();
    let err = managers.value(&r("secret:v:../../sys/policies")).await.unwrap_err();
    assert!(err.message.contains("not a usable secret name"), "{}", err.message);
    assert!(managers.write("v", "a/../b", "x").await.is_err());
    assert_eq!(mock.state.request_count(), 0, "nothing was sent");
}

#[tokio::test]
async fn google_kms_decrypts_what_the_configuration_holds() {
    let mock = mock().await;
    let key = lv_mock_provider::MOCK_KMS_KEY;
    let config = manager(&format!(
        "{{name: gk, kind: google_kms, google_kms: {{key: \"{key}\", endpoint: \"http://{}/gkms\", credentials: {{access_token: mock-google-token}}}}}}",
        mock.addr
    ));
    let managers = Managers::new(&[config]).unwrap();
    let wrapped = lv_mock_provider::mock_wrap("a key-encryption key of 32 characters or more");
    let url_safe = wrapped.replace('+', "-").replace('/', "_").trim_end_matches('=').to_string();
    let json = lv_mock_provider::mock_wrap(r#"{"api_key":"sk-kms"}"#);
    let wanted = [
        r(&format!("secret:gk:{wrapped}")),
        r(&format!("secret:gk:{url_safe}")),
        r(&format!("secret:gk:{json}#api_key")),
    ];
    let values = managers.read_all(&wanted).await.unwrap();
    assert_eq!(values[&wanted[0]], "a key-encryption key of 32 characters or more");
    assert_eq!(values[&wanted[1]], values[&wanted[0]], "either base64 alphabet");
    assert_eq!(values[&wanted[2]], "sk-kms", "fields of a JSON plaintext");

    let garbage = base64_of("not from this key");
    let err = managers.read_all(&[r(&format!("secret:gk:{garbage}"))]).await.unwrap_err();
    assert!(err.contains("cannot decrypt"), "{err}");
    let err = managers.write("gk", "anything", "value").await.unwrap_err();
    assert!(err.contains("stores no secrets"), "{err}");
}

fn base64_of(text: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(text)
}

#[tokio::test]
async fn aws_kms_decrypts_with_signed_requests_and_the_key_named() {
    let mock = mock().await;
    let key = lv_mock_provider::MOCK_KMS_KEY;
    let creds = "credentials: {aws_access_key_id: MOCKAKID, aws_secret_access_key: mock-secret}";
    let config = manager(&format!(
        "{{name: ak, kind: aws_kms, aws_kms: {{region: eu-west-1, key_id: \"{key}\", endpoint: \"http://{}/aws-kms\", {creds}}}}}",
        mock.addr
    ));
    let managers = Managers::new(&[config]).unwrap();
    let wrapped = lv_mock_provider::mock_wrap("sk-from-aws-kms");
    assert_eq!(managers.value(&r(&format!("secret:ak:{wrapped}"))).await.unwrap(), "sk-from-aws-kms");
    let sent = mock.state.requests().into_iter().find(|q| q.path == "/aws/kms").unwrap();
    assert!(sent.headers["authorization"].contains("/eu-west-1/kms/aws4_request"), "{:?}", sent.headers);
    assert_eq!(sent.body["KeyId"], key);

    let other = manager(&format!(
        "{{name: ak2, kind: aws_kms, aws_kms: {{region: eu-west-1, key_id: other-key, endpoint: \"http://{}/aws-kms\", {creds}}}}}",
        mock.addr
    ));
    let err = Managers::new(&[other]).unwrap().read_all(&[r(&format!("secret:ak2:{wrapped}"))]).await.unwrap_err();
    assert!(err.contains("IncorrectKeyException") && !err.contains("sk-from"), "{err}");
}

#[tokio::test]
async fn conjur_signs_in_with_an_api_key_and_again_when_its_token_is_refused() {
    let mock = mock().await;
    mock.state.put_secret("conjur:prod/llm/openai", "sk-c-one");
    mock.state.put_secret("conjur:prod/llm/openai", "sk-c-two");
    let config = manager(&format!(
        "{{name: cj, kind: cyberark_conjur, conjur: {{url: \"http://{}/conjur\", account: mock, login: host/llmvega, api_key: mock-api-key}}}}",
        mock.addr
    ));
    let managers = Managers::new(&[config]).unwrap();
    let wanted = [r("secret:cj:prod/llm/openai"), r("secret:cj:prod/llm/openai@1")];
    let values = managers.read_all(&wanted).await.unwrap();
    assert_eq!((values[&wanted[0]].as_str(), values[&wanted[1]].as_str()), ("sk-c-two", "sk-c-one"));
    assert_eq!(mock.state.tokens_issued.load(std::sync::atomic::Ordering::SeqCst), 1, "one sign-in for both");

    // Writing adds a value to a declared variable; a refused token is replaced once.
    mock.state.revoke_vault_logins();
    managers.write("cj", "prod/llm/openai", "sk-c-three").await.unwrap();
    assert_eq!(mock.state.secret_versions("conjur:prod/llm/openai").last().unwrap(), "sk-c-three");
    assert_eq!(mock.state.tokens_issued.load(std::sync::atomic::Ordering::SeqCst), 2);
    let err = managers.write("cj", "undeclared", "x").await.unwrap_err();
    assert!(err.contains("declare it"), "{err}");
    let err = managers.read_all(&[r("secret:cj:prod/llm/openai@two")]).await.unwrap_err();
    assert!(err.contains("a number"), "{err}");

    let wrong = manager(&format!(
        "{{name: cj2, kind: cyberark_conjur, conjur: {{url: \"http://{}/conjur\", account: mock, login: host/llmvega, api_key: wrong}}}}",
        mock.addr
    ));
    let err = Managers::new(&[wrong]).unwrap().read_all(&[r("secret:cj2:prod/llm/openai")]).await.unwrap_err();
    assert!(err.contains("refused the sign-in"), "{err}");
}

#[tokio::test]
async fn a_store_of_ones_own_is_read_and_written_over_http() {
    let mock = mock().await;
    mock.state.put_secret("custom:llm/openai", "sk-own-one");
    mock.state.put_secret("custom:llm/openai", "sk-own-two");
    let config = manager(&format!(
        "{{name: own, kind: custom, custom: {{url: \"http://{}/custom-sm\", headers: {{x-api-key: mock-custom}}}}}}",
        mock.addr
    ));
    let managers = Managers::new(&[config]).unwrap();
    let wanted = [r("secret:own:llm/openai"), r("secret:own:llm/openai@1")];
    let values = managers.read_all(&wanted).await.unwrap();
    assert_eq!((values[&wanted[0]].as_str(), values[&wanted[1]].as_str()), ("sk-own-two", "sk-own-one"));
    managers.write("own", "keys/k-1", "made").await.unwrap();
    assert_eq!(mock.state.secret_versions("custom:keys/k-1"), ["made"]);
    let err = managers.read_all(&[r("secret:own:llm/missing")]).await.unwrap_err();
    assert!(err.contains("no such secret"), "{err}");

    let unsigned =
        manager(&format!("{{name: own2, kind: custom, custom: {{url: \"http://{}/custom-sm\"}}}}", mock.addr));
    let err = Managers::new(&[unsigned]).unwrap().read_all(&[r("secret:own2:llm/openai")]).await.unwrap_err();
    assert!(err.contains("401"), "{err}");
}
