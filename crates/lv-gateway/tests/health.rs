//! `llmvega health`, which container health checks run because the images have no shell or curl:
//! it succeeds against a gateway that is ready and fails against anything else.

use std::{process::Command, time::Duration};

use lv_config::Config;
use lv_gateway::AppState;

const MASTER: &str = "sk-master-0123456789abcdef";

fn health(url: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_llmvega")).args(["health", "--url", url]).output().unwrap()
}

#[tokio::test]
async fn health_succeeds_only_against_a_ready_gateway() {
    let yaml = format!(
        "auth: {{master_key: {MASTER}}}\nmodel_groups: [{{name: g, deployments: [{{provider: openai, model: m, api_base: \"http://127.0.0.1:9/v1\", api_key: k}}]}}]\n"
    );
    let cfg = Config::from_yaml(&yaml, &|_| None).unwrap();
    let state = AppState::from_config(&cfg).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (_stop, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(lv_gateway::serve_with_shutdown(listener, state, 1 << 20, Duration::from_secs(1), async {
        rx.await.ok();
    }));

    let ready = format!("{base}/readyz");
    let out = tokio::task::spawn_blocking(move || health(&ready)).await.unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let missing = format!("{base}/no-such-page");
    let out = tokio::task::spawn_blocking(move || health(&missing)).await.unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("404"));

    let out = tokio::task::spawn_blocking(|| health("http://127.0.0.1:9/readyz")).await.unwrap();
    assert!(!out.status.success());
}
