//! Runs the mock provider standalone: `MOCK_PORT` (default 9999), `MOCK_API_KEY` (default `mock-key`).
//! With `MOCK_SMTP_PORT` it also takes mail there, listed at `GET /_mock/mail`.

#[tokio::main]
async fn main() {
    let port: u16 = std::env::var("MOCK_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(9999);
    let key = std::env::var("MOCK_API_KEY").unwrap_or_else(|_| "mock-key".into());
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await.expect("bind");
    let mock = lv_mock_provider::MockProvider::serve(listener, &key).await;
    if let Some(smtp) = std::env::var("MOCK_SMTP_PORT").ok().and_then(|p| p.parse::<u16>().ok()) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", smtp)).await.expect("bind smtp");
        tokio::spawn(lv_mock_provider::mail::serve_smtp(listener, mock.state.clone()));
        println!("mock mail server listening on 127.0.0.1:{smtp}");
    }
    println!("mock provider listening on http://{} (OpenAI base {})", mock.addr, mock.openai_base());
    tokio::signal::ctrl_c().await.ok();
}
