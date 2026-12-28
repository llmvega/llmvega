//! TLS from the outside: the gateway serves HTTPS with HSTS and picks up a renewed certificate
//! without a restart, keeping the one in use when the new files do not fit together. Calls to a
//! provider behind mutual TLS present the deployment's client certificate and trust its authority.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{Json, Router, routing::post};
use lv_config::Config;
use lv_gateway::{AppState, tls};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use serde_json::{Value, json};
use uuid::Uuid;

const MASTER: &str = "sk-master-0123456789abcdef";
/// The one model group a configuration needs; never called here.
const GROUP: &str = "model_groups: [{name: g, deployments: [{provider: openai, model: m, api_base: \"http://127.0.0.1:9/v1\", api_key: k}]}]";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls").join(name)
}

fn der(name: &str) -> Vec<u8> {
    CertificateDer::pem_file_iter(fixture(name)).unwrap().next().unwrap().unwrap().as_ref().to_vec()
}

/// A client trusting only the test authority, that reports the certificate it was shown.
fn client() -> reqwest::Client {
    let ca = reqwest::Certificate::from_pem(&std::fs::read(fixture("ca.pem")).unwrap()).unwrap();
    reqwest::Client::builder()
        .add_root_certificate(ca)
        .tls_built_in_root_certs(false)
        .tls_info(true)
        .pool_max_idle_per_host(0)
        .build()
        .unwrap()
}

/// The certificate a new connection to `url` is shown.
async fn shown(url: &str) -> Vec<u8> {
    let resp = client().get(url).send().await.unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    resp.extensions().get::<reqwest::tls::TlsInfo>().unwrap().peer_certificate().unwrap().to_vec()
}

async fn start(yaml: &str) -> (String, tokio::sync::oneshot::Sender<()>, Arc<tls::Certificates>) {
    let cfg = Config::from_yaml(yaml, &|_| None).unwrap();
    let t = cfg.server.tls.clone().unwrap();
    let state = AppState::from_config(&cfg).await.unwrap();
    let certs = tls::Certificates::load(&t.cert_file, &t.key_file).unwrap();
    certs.watch(Duration::from_millis(100));
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("https://localhost:{}", tcp.local_addr().unwrap().port());
    let listener = tls::listen(tcp, certs.server_config().unwrap()).unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(lv_gateway::serve_with_shutdown(listener, state, 1 << 20, Duration::from_secs(1), async {
        rx.await.ok();
    }));
    (base, tx, certs)
}

fn copy(from: &str, to: &Path) {
    std::fs::write(to, std::fs::read(fixture(from)).unwrap()).unwrap();
}

#[tokio::test]
async fn https_is_served_with_hsts_and_a_renewed_certificate_is_used_without_a_restart() {
    let dir = std::env::temp_dir().join(format!("lv-tls-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    copy("server-a.pem", &cert);
    copy("server-a.key", &key);
    let yaml = format!(
        "server: {{tls: {{cert_file: \"{}\", key_file: \"{}\"}}}}\nauth: {{master_key: {MASTER}}}\n{GROUP}\n",
        cert.display(),
        key.display()
    );
    let (base, _stop, _certs) = start(&yaml).await;
    let health = format!("{base}/healthz");

    let resp = client().get(&health).send().await.unwrap();
    assert!(resp.status().is_success());
    assert_eq!(resp.headers()["strict-transport-security"], "max-age=31536000");
    assert_eq!(shown(&health).await, der("server-a.pem"));

    // A certificate without its key is not taken up: the one in use stays.
    copy("server-b.pem", &cert);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(shown(&health).await, der("server-a.pem"));

    // With its key it is, for new connections, without a restart.
    copy("server-b.key", &key);
    let mut now = Vec::new();
    for _ in 0..50 {
        now = shown(&health).await;
        if now == der("server-b.pem") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(now, der("server-b.pem"));
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn hsts_can_be_set_without_tls_or_turned_off() {
    let cfg = |server: &str| {
        Config::from_yaml(&format!("server: {server}\nauth: {{master_key: {MASTER}}}\n{GROUP}\n"), &|_| None)
    };
    assert_eq!(cfg("{hsts_max_age_secs: 600}").unwrap().server.hsts().as_deref(), Some("max-age=600"));
    assert_eq!(cfg("{port: 4000}").unwrap().server.hsts(), None);
    let off = format!("{{hsts_max_age_secs: 0, tls: {{cert_file: \"{}\", key_file: \"{}\"}}}}", "c.pem", "k.pem");
    assert_eq!(cfg(&off).unwrap().server.hsts(), None);
    let err = cfg("{tls: {cert_file: c.pem, key_file: k.pem, reload_secs: 0}}").unwrap_err().to_string();
    assert!(err.contains("server.tls.reload_secs"), "{err}");
}

/// An OpenAI-style provider that answers only clients presenting a certificate from the test
/// authority.
async fn provider_behind_mutual_tls() -> (u16, Arc<AtomicUsize>) {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_file_iter(fixture("ca.pem")).unwrap() {
        roots.add(c.unwrap()).unwrap();
    }
    let verifier =
        rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone()).build().unwrap();
    let chain = CertificateDer::pem_file_iter(fixture("server-a.pem")).unwrap().map(Result::unwrap).collect();
    let key = PrivateKeyDer::from_pem_file(fixture("server-a.key")).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain, key)
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": body["model"],
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "over mutual TLS"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 3, "completion_tokens": 3, "total_tokens": 6}
                }))
            }
        }),
    );
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = tcp.local_addr().unwrap().port();
    let listener = tls::listen(tcp, config).unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.ok() });
    (port, calls)
}

#[tokio::test]
async fn a_provider_behind_mutual_tls_is_called_with_the_deployments_certificate() {
    let (port, calls) = provider_behind_mutual_tls().await;
    let (ca, cert, key) = (fixture("ca.pem"), fixture("client.pem"), fixture("client.key"));
    let base = format!("https://localhost:{port}/v1");
    let yaml = format!(
        r#"
auth: {{master_key: {MASTER}}}
model_groups:
  - name: with-cert
    deployments:
      - {{provider: openai, model: m, api_base: "{base}", api_key: k, tls: {{ca_file: "{ca}", cert_file: "{cert}", key_file: "{key}"}}}}
  - name: without-cert
    deployments:
      - {{provider: openai, model: m, api_base: "{base}", api_key: k, tls: {{ca_file: "{ca}"}}}}
  - name: untrusted
    deployments:
      - {{provider: openai, model: m, api_base: "{base}", api_key: k}}
routing: {{num_retries: 0, retry_backoff_ms: 1}}
"#,
        ca = ca.display(),
        cert = cert.display(),
        key = key.display(),
    );
    let cfg = Config::from_yaml(&yaml, &|_| None).unwrap();
    let state = AppState::from_config(&cfg).await.unwrap();
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw = format!("http://{}", tcp.local_addr().unwrap());
    let (_stop, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(lv_gateway::serve_with_shutdown(tcp, state, 1 << 20, Duration::from_secs(1), async {
        rx.await.ok();
    }));
    let chat = |model: &str| {
        reqwest::Client::new()
            .post(format!("{gw}/v1/chat/completions"))
            .bearer_auth(MASTER)
            .json(&json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
    };

    let resp = chat("with-cert").await.unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "over mutual TLS");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    for model in ["without-cert", "untrusted"] {
        let resp = chat(model).await.unwrap();
        assert!(!resp.status().is_success(), "{model}: {}", resp.status());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the provider answered no one else");
}

#[tokio::test]
async fn a_deployments_tls_files_are_checked() {
    let cfg = |tls: &str| {
        Config::from_yaml(
            &format!(
                "auth: {{master_key: {MASTER}}}\nmodel_groups:\n  - name: g\n    deployments:\n      - {{provider: openai, model: m, api_key: k, tls: {tls}}}\n"
            ),
            &|_| None,
        )
    };
    let err = cfg("{cert_file: c.pem}").unwrap_err().to_string();
    assert!(err.contains("cert_file and key_file together"), "{err}");
    let err = cfg("{}").unwrap_err().to_string();
    assert!(err.contains("tls sets nothing"), "{err}");
    // A file that cannot be read stops the start, naming it.
    let cfg = cfg("{ca_file: /nonexistent/ca.pem}").unwrap();
    let err = AppState::from_config(&cfg).await.err().expect("refused").to_string();
    assert!(err.contains("/nonexistent/ca.pem"), "{err}");
}
