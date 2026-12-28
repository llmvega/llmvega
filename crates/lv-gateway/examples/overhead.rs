//! Measures the latency the gateway adds on top of the upstream.
//!
//! Sends identical requests directly to the mock provider and through the gateway, sequentially
//! (latency) and concurrently (throughput), and reports the difference. Driven by
//! scripts/bench-overhead.sh; configuration comes from environment variables:
//! BENCH_DIRECT (mock OpenAI base), BENCH_GATEWAY (gateway base), BENCH_KEY, BENCH_N, BENCH_CONCURRENCY.

use std::time::{Duration, Instant};

use futures::{StreamExt, stream};
use serde_json::json;

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    sorted[((sorted.len() as f64 - 1.0) * p).round() as usize]
}

async fn one(client: &reqwest::Client, url: &str, key: &str, model: &str, stream: bool) -> Duration {
    let body = json!({"model": model, "stream": stream, "messages": [{"role": "user", "content": "benchmark request with a few words"}]});
    let start = Instant::now();
    let resp = client.post(url).bearer_auth(key).json(&body).send().await.expect("request");
    assert!(resp.status().is_success(), "status {}", resp.status());
    resp.bytes().await.expect("body");
    start.elapsed()
}

struct Stats {
    p50: Duration,
    p99: Duration,
    mean: Duration,
}

async fn sequential(client: &reqwest::Client, url: &str, key: &str, model: &str, n: usize, stream: bool) -> Stats {
    for _ in 0..50 {
        one(client, url, key, model, stream).await; // warm-up: connection pool, caches
    }
    let mut samples = Vec::with_capacity(n);
    for _ in 0..n {
        samples.push(one(client, url, key, model, stream).await);
    }
    samples.sort();
    let mean = samples.iter().sum::<Duration>() / n as u32;
    Stats { p50: percentile(&samples, 0.5), p99: percentile(&samples, 0.99), mean }
}

async fn throughput(client: &reqwest::Client, url: &str, key: &str, model: &str, n: usize, concurrency: usize) -> f64 {
    let start = Instant::now();
    stream::iter(0..n)
        .for_each_concurrent(concurrency, |_| async {
            one(client, url, key, model, false).await;
        })
        .await;
    n as f64 / start.elapsed().as_secs_f64()
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

#[tokio::main]
async fn main() {
    let direct = std::env::var("BENCH_DIRECT").expect("BENCH_DIRECT");
    let gateway = std::env::var("BENCH_GATEWAY").expect("BENCH_GATEWAY");
    let key = std::env::var("BENCH_KEY").expect("BENCH_KEY");
    let n: usize = std::env::var("BENCH_N").ok().and_then(|v| v.parse().ok()).unwrap_or(2000);
    let concurrency: usize = std::env::var("BENCH_CONCURRENCY").ok().and_then(|v| v.parse().ok()).unwrap_or(64);
    let client = reqwest::Client::builder().pool_max_idle_per_host(concurrency).build().unwrap();
    let direct_url = format!("{direct}/chat/completions");
    let gateway_url = format!("{gateway}/v1/chat/completions");

    println!("requests per measurement: {n}, concurrency for throughput: {concurrency}\n");
    for stream in [false, true] {
        let d = sequential(&client, &direct_url, "mock-key", "mock-gpt", n, stream).await;
        let g = sequential(&client, &gateway_url, &key, "gpt", n, stream).await;
        println!("{} (sequential)", if stream { "streaming" } else { "non-streaming" });
        println!("  direct : p50 {:>7.3} ms   p99 {:>7.3} ms   mean {:>7.3} ms", ms(d.p50), ms(d.p99), ms(d.mean));
        println!("  gateway: p50 {:>7.3} ms   p99 {:>7.3} ms   mean {:>7.3} ms", ms(g.p50), ms(g.p99), ms(g.mean));
        println!(
            "  added  : p50 {:>7.3} ms   p99 {:>7.3} ms   mean {:>7.3} ms\n",
            ms(g.p50.saturating_sub(d.p50)),
            ms(g.p99.saturating_sub(d.p99)),
            ms(g.mean.saturating_sub(d.mean))
        );
    }
    let td = throughput(&client, &direct_url, "mock-key", "mock-gpt", n * 2, concurrency).await;
    let tg = throughput(&client, &gateway_url, &key, "gpt", n * 2, concurrency).await;
    println!("throughput (non-streaming, {concurrency} concurrent)");
    println!("  direct : {td:>9.0} req/s");
    println!("  gateway: {tg:>9.0} req/s");
}
