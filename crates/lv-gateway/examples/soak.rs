//! Sends steady mixed traffic through the gateway for a while and reports each minute.
//!
//! Run by `scripts/soak.sh`, which starts the mock provider and the gateway. Environment:
//! SOAK_ONLY (plain, stream or cut: only that kind). SOAK_GATEWAY (gateway bases, comma-separated; workers take turns), SOAK_KEY, SOAK_SECS (default 3600), SOAK_CONCURRENCY (default 32).
//! Of every ten requests, five are plain, four stream, and one streams from a model that fails partway.
//! Prints one tab-separated line a minute: elapsed seconds, requests, requests/s, p50 ms, p99 ms,
//! answers other than expected. Exits non-zero if any answer was not what that kind of request gets.

use futures::StreamExt;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

#[derive(Default)]
struct Minute {
    latencies_us: Vec<u64>,
    unexpected: u64,
}

/// Why answers were not as expected, over the whole run.
type Reasons = Arc<Mutex<std::collections::BTreeMap<String, u64>>>;

/// Sends one request; `None` if the answer is what that kind of request gets, else why not.
async fn one(client: &reqwest::Client, url: &str, key: &str, n: u64, only: Option<u64>) -> Option<String> {
    let (model, stream) = match only.unwrap_or(n % 10) {
        0..=4 => ("gpt", false),
        5..=8 => ("gpt", true),
        _ => ("cut", true),
    };
    let kind = if model == "cut" {
        "cut stream"
    } else if stream {
        "stream"
    } else {
        "plain"
    };
    let body = json!({"model": model, "stream": stream, "messages": [{"role": "user", "content": format!("soak request {n}")}]});
    let resp = match client.post(url).bearer_auth(key).json(&body).send().await {
        Ok(resp) => resp,
        Err(e) => {
            // The innermost cause says what went wrong on the connection.
            let mut cause: &dyn std::error::Error = &e;
            while let Some(inner) = cause.source() {
                cause = inner;
            }
            return Some(format!("{kind}: no answer ({cause})"));
        }
    };
    let status = resp.status();
    let text = resp.text().await;
    if status != 200 {
        let code = text
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v["error"]["code"].as_str().map(str::to_string));
        return Some(format!("{kind}: HTTP {} {}", status.as_u16(), code.unwrap_or_default()));
    }
    let Ok(text) = text else {
        return (model != "cut").then(|| format!("{kind}: body cut off"));
    };
    let ok = match (model, stream) {
        ("gpt", false) => text.contains("\"choices\""),
        ("gpt", true) => text.contains("data: [DONE]"),
        _ => text.contains("\"error\""),
    };
    (!ok).then(|| format!("{kind}: unexpected body"))
}

#[tokio::main]
async fn main() {
    let gateway = std::env::var("SOAK_GATEWAY").expect("SOAK_GATEWAY");
    let key = std::env::var("SOAK_KEY").expect("SOAK_KEY");
    let secs: u64 = std::env::var("SOAK_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(3600);
    let concurrency: usize = std::env::var("SOAK_CONCURRENCY").ok().and_then(|v| v.parse().ok()).unwrap_or(32);
    // SOAK_ONLY=plain|stream|cut sends only that kind of request.
    let only = std::env::var("SOAK_ONLY").ok().map(|k| match k.as_str() {
        "plain" => 0,
        "stream" => 5,
        "cut" => 9,
        other => panic!("SOAK_ONLY is plain, stream or cut, not {other}"),
    });
    let urls: Vec<String> = gateway.split(',').map(|g| format!("{}/v1/chat/completions", g.trim())).collect();
    let client = reqwest::Client::builder().pool_max_idle_per_host(concurrency).build().unwrap();
    let minute = Arc::new(Mutex::new(Minute::default()));
    let counter = Arc::new(AtomicU64::new(0));
    let total_unexpected = Arc::new(AtomicU64::new(0));
    let reasons = Reasons::default();
    let end = Instant::now() + Duration::from_secs(secs);
    let start = Instant::now();

    let reporter = {
        let minute = minute.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            tick.tick().await;
            println!("secs\trequests\treq_per_s\tp50_ms\tp99_ms\tunexpected");
            loop {
                tick.tick().await;
                let mut m = std::mem::take(&mut *minute.lock().await);
                m.latencies_us.sort_unstable();
                let n = m.latencies_us.len();
                let at = |q: f64| {
                    m.latencies_us.get(((n as f64 * q) as usize).min(n.saturating_sub(1))).copied().unwrap_or(0)
                };
                println!(
                    "{}\t{}\t{:.0}\t{:.2}\t{:.2}\t{}",
                    start.elapsed().as_secs(),
                    n,
                    n as f64 / 60.0,
                    at(0.5) as f64 / 1000.0,
                    at(0.99) as f64 / 1000.0,
                    m.unexpected
                );
            }
        })
    };

    let workers: Vec<_> = (0..concurrency)
        .map(|i| {
            let url = urls[i % urls.len()].clone();
            let (client, key, minute, counter, total_unexpected, reasons) = (
                client.clone(),
                key.clone(),
                minute.clone(),
                counter.clone(),
                total_unexpected.clone(),
                reasons.clone(),
            );
            tokio::spawn(async move {
                while Instant::now() < end {
                    let n = counter.fetch_add(1, Ordering::Relaxed);
                    let t = Instant::now();
                    let why = one(&client, &url, &key, n, only).await;
                    let mut m = minute.lock().await;
                    m.latencies_us.push(t.elapsed().as_micros() as u64);
                    if let Some(why) = why {
                        m.unexpected += 1;
                        drop(m);
                        total_unexpected.fetch_add(1, Ordering::Relaxed);
                        *reasons.lock().await.entry(why).or_default() += 1;
                    }
                }
            })
        })
        .collect();
    futures::stream::iter(workers).for_each(|w| async { w.await.unwrap() }).await;
    reporter.abort();
    let sent = counter.load(Ordering::Relaxed);
    let bad = total_unexpected.load(Ordering::Relaxed);
    for (why, count) in reasons.lock().await.iter() {
        println!("unexpected\t{count}\t{why}");
    }
    println!("sent {sent} requests in {}s, {bad} unexpected answers", start.elapsed().as_secs());
    if bad > 0 {
        std::process::exit(1);
    }
}
