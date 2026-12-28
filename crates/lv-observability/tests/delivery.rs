//! Delivery against collectors run here: a webhook receiver and an OTLP receiver that answer as
//! told, Redis when `LV_TEST_REDIS_URL` is set, and Azurite when `LV_TEST_AZURE_ENDPOINT` is.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Router, body::Bytes, extract::State, http::HeaderMap, http::StatusCode, routing::post};
use lv_observability::{
    DeliverySettings, Destination, ExportHub, Exporter, LogEvent, ObjectExporter, OtlpExporter, Owner, Redaction,
    SIGNATURE_HEADER, WebhookExporter, signature,
};
use lv_store::UsageEvent;
use prost::Message;
use uuid::Uuid;

/// What a collector was sent, and how it is to answer the next requests.
#[derive(Default)]
struct Collector {
    received: Mutex<Vec<(HeaderMap, Bytes)>>,
    answers: Mutex<VecDeque<StatusCode>>,
    /// How long to take over the next request, once.
    pause: Mutex<Option<Duration>>,
}

async fn take(State(c): State<Arc<Collector>>, headers: HeaderMap, body: Bytes) -> StatusCode {
    // The answer is chosen on arrival, before any pause.
    let answer = c.answers.lock().unwrap().pop_front().unwrap_or(StatusCode::OK);
    let pause = c.pause.lock().unwrap().take();
    if let Some(pause) = pause {
        tokio::time::sleep(pause).await;
    }
    if answer.is_success() {
        c.received.lock().unwrap().push((headers, body));
    }
    answer
}

/// A collector on a port of its own, taking webhooks at `/hook` and OTLP at `/v1/logs`.
async fn collector() -> (Arc<Collector>, String) {
    let c = Arc::new(Collector::default());
    let app = Router::new().route("/hook", post(take)).route("/v1/logs", post(take)).with_state(c.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (c, address)
}

/// The request ids a webhook collector has been sent, in order.
fn ids_received(c: &Collector) -> Vec<Uuid> {
    c.received
        .lock()
        .unwrap()
        .iter()
        .flat_map(|(_, body)| {
            let batch: serde_json::Value = serde_json::from_slice(body).unwrap();
            batch["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["request_id"].as_str().unwrap().parse().unwrap())
                .collect::<Vec<_>>()
        })
        .collect()
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..400 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting until {what}");
}

fn settings() -> DeliverySettings {
    DeliverySettings {
        batch_size: 50,
        flush: Duration::from_millis(50),
        retry_for: Duration::from_secs(20),
        claim_after: Duration::from_secs(1),
        max_backlog: 10_000,
        trim_every: Duration::from_millis(500),
    }
}

fn webhook(id: &str, owner: Owner, url: &str, secret: Option<&str>) -> Destination {
    Destination {
        id: id.into(),
        name: id.into(),
        owner,
        redaction: Redaction::default(),
        exporter: Arc::new(WebhookExporter::new(url, &BTreeMap::new(), secret).unwrap()),
        version: "1".into(),
    }
}

fn event(team: Option<Uuid>) -> UsageEvent {
    UsageEvent {
        request_id: Uuid::now_v7(),
        started_at: chrono::Utc::now(),
        ended_at: chrono::Utc::now(),
        call_type: "chat".into(),
        status: "success".into(),
        http_status: 200,
        team_id: team,
        ..Default::default()
    }
}

fn redis() -> Option<(String, String)> {
    let url = std::env::var("LV_TEST_REDIS_URL").ok()?;
    Some((url, format!("exp{}", Uuid::new_v4().simple())))
}

#[tokio::test]
async fn without_redis_events_arrive_signed_and_once() {
    let (c, address) = collector().await;
    let hub = ExportHub::new(settings(), None);
    hub.set(vec![webhook("hook", Owner::Instance, &format!("{address}/hook"), Some("0123456789abcdef"))]);
    let sent: Vec<UsageEvent> = (0..120).map(|_| event(None)).collect();
    hub.accept(&sent).await;
    wait_until("all arrive", || ids_received(&c).len() >= 120).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut got = ids_received(&c);
    got.sort();
    let mut want: Vec<Uuid> = sent.iter().map(|e| e.request_id).collect();
    want.sort();
    assert_eq!(got, want, "each once");
    assert!(c.received.lock().unwrap().iter().all(|(_, b)| {
        serde_json::from_slice::<serde_json::Value>(b).unwrap()["events"].as_array().unwrap().len() <= 50
    }));
    // Each batch is signed over the time and the body as sent.
    for (headers, body) in c.received.lock().unwrap().iter() {
        let header = headers[SIGNATURE_HEADER].to_str().unwrap();
        let t: i64 = header.split(',').next().unwrap().strip_prefix("t=").unwrap().parse().unwrap();
        assert_eq!(header, signature(b"0123456789abcdef", t, body));
    }
    let stats = hub.stats();
    assert_eq!((stats[0].delivered, stats[0].dead_lettered, stats[0].dropped), (120, 0, 0));
}

#[tokio::test]
async fn a_failing_destination_is_tried_again_and_a_refusal_is_given_up_on() {
    let (c, address) = collector().await;
    let hub = ExportHub::new(settings(), None);
    hub.set(vec![webhook("hook", Owner::Instance, &format!("{address}/hook"), None)]);
    // Down for two tries, then back.
    c.answers.lock().unwrap().extend([StatusCode::SERVICE_UNAVAILABLE, StatusCode::SERVICE_UNAVAILABLE]);
    let first = event(None);
    hub.accept(std::slice::from_ref(&first)).await;
    wait_until("it gets through", || ids_received(&c) == vec![first.request_id]).await;
    // The collector may answer before the hub counts the delivery.
    wait_until("it is counted", || hub.stats()[0].delivered == 1).await;
    let stats = hub.stats();
    assert_eq!((stats[0].delivered, stats[0].failed_attempts, stats[0].dead_lettered), (1, 2, 0));
    assert!(stats[0].last_error.as_deref().unwrap().contains("503"));
    // A refusal of what was sent is not tried again.
    c.answers.lock().unwrap().push_back(StatusCode::BAD_REQUEST);
    hub.accept(&[event(None)]).await;
    wait_until("it is given up on", || hub.stats()[0].dead_lettered == 1).await;
    assert_eq!(hub.stats()[0].failed_attempts, 3, "one try only");
    // And what follows is not held up by it.
    let after = event(None);
    hub.accept(std::slice::from_ref(&after)).await;
    wait_until("the next arrives", || ids_received(&c).contains(&after.request_id)).await;
}

#[tokio::test]
async fn retries_stop_after_their_time() {
    let (c, address) = collector().await;
    let hub = ExportHub::new(DeliverySettings { retry_for: Duration::from_millis(1500), ..settings() }, None);
    hub.set(vec![webhook("hook", Owner::Instance, &format!("{address}/hook"), None)]);
    c.answers.lock().unwrap().extend([StatusCode::BAD_GATEWAY; 20]);
    hub.accept(&[event(None)]).await;
    wait_until("it is given up on", || hub.stats()[0].dead_lettered == 1).await;
    let tries = hub.stats()[0].failed_attempts;
    assert!((2..=3).contains(&tries), "1s then 2s apart, within 1.5s: {tries}");
    assert!(ids_received(&c).is_empty());
}

#[tokio::test]
async fn a_teams_destination_hears_only_of_its_team_and_a_left_out_request_goes_nowhere() {
    let (everything, a) = collector().await;
    let (only_team, b) = collector().await;
    let team = Uuid::now_v7();
    let hub = ExportHub::new(settings(), None);
    hub.set(vec![
        webhook("all", Owner::Instance, &format!("{a}/hook"), None),
        webhook("team", Owner::Team(team), &format!("{b}/hook"), None),
    ]);
    let ours = event(Some(team));
    let theirs = event(Some(Uuid::now_v7()));
    // A key left out of exports is sent nowhere, even to its own team's destination.
    let key = Uuid::now_v7();
    hub.leave_out(lv_observability::LeftOut { keys: std::collections::HashSet::from([key]), ..Default::default() });
    let left_out = UsageEvent { api_key_id: Some(key), ..event(Some(team)) };
    hub.accept(&[ours.clone(), theirs.clone(), left_out]).await;
    wait_until("both arrive", || ids_received(&everything).len() == 2 && ids_received(&only_team).len() == 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut all = ids_received(&everything);
    all.sort();
    let mut want = vec![ours.request_id, theirs.request_id];
    want.sort();
    assert_eq!(all, want);
    assert_eq!(ids_received(&only_team), vec![ours.request_id]);
}

#[tokio::test]
async fn otlp_collectors_get_records_they_can_read() {
    let (c, address) = collector().await;
    let hub = ExportHub::new(settings(), None);
    hub.set(vec![Destination {
        id: "otel".into(),
        name: "otel".into(),
        owner: Owner::Instance,
        redaction: Redaction::default(),
        exporter: Arc::new(
            OtlpExporter::new(&address, &BTreeMap::from([("x-api-key".to_string(), "k".to_string())])).unwrap(),
        ),
        version: "1".into(),
    }]);
    let sent = event(None);
    hub.accept(std::slice::from_ref(&sent)).await;
    wait_until("it arrives", || !c.received.lock().unwrap().is_empty()).await;
    let (headers, body) = c.received.lock().unwrap()[0].clone();
    assert_eq!(headers["content-type"], "application/x-protobuf");
    assert_eq!(headers["x-api-key"], "k");
    let request =
        opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest::decode(body.as_ref()).unwrap();
    let record = &request.resource_logs[0].scope_logs[0].log_records[0];
    let id = record.attributes.iter().find(|a| a.key == "llmvega.request_id").unwrap();
    assert_eq!(
        id.value.as_ref().unwrap().value,
        Some(opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(sent.request_id.to_string()))
    );
}

#[tokio::test]
async fn instances_share_the_work_through_redis_and_each_event_arrives_once() {
    let Some((url, namespace)) = redis() else {
        eprintln!("skipping: LV_TEST_REDIS_URL is not set");
        return;
    };
    let (c, address) = collector().await;
    let one = ExportHub::new(settings(), Some((&url, &namespace)));
    let two = ExportHub::new(settings(), Some((&url, &namespace)));
    for hub in [&one, &two] {
        hub.set(vec![webhook("hook", Owner::Instance, &format!("{address}/hook"), None)]);
    }
    // Both join the stream before anything is handed over: a group starts at what comes next.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut want = Vec::new();
    for round in 0..10 {
        let batch: Vec<UsageEvent> = (0..30).map(|_| event(None)).collect();
        want.extend(batch.iter().map(|e| e.request_id));
        if round % 2 == 0 { &one } else { &two }.accept(&batch).await;
    }
    wait_until("all arrive", || ids_received(&c).len() >= 300).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut got = ids_received(&c);
    got.sort();
    want.sort();
    assert_eq!(got, want, "each once, between them");
    let delivered: Vec<u64> = [&one, &two].iter().map(|h| h.stats()[0].delivered).collect();
    assert_eq!(delivered.iter().sum::<u64>(), 300);
    // All of it is acknowledged, so none is taken over and sent again.
    let mut redis = lv_router::redis_connection(&url).await.unwrap();
    let stream = format!("{namespace}:export");
    let pending: redis::Value =
        redis::cmd("XPENDING").arg(&stream).arg("export:hook").query_async(&mut redis).await.unwrap();
    assert!(matches!(&pending, redis::Value::Array(v) if v.first() == Some(&redis::Value::Int(0))), "{pending:?}");
    let _: () = redis::cmd("DEL").arg(&stream).query_async(&mut redis).await.unwrap();
}

#[tokio::test]
async fn a_batch_an_instance_stopped_working_on_is_taken_over() {
    let Some((url, namespace)) = redis() else {
        eprintln!("skipping: LV_TEST_REDIS_URL is not set");
        return;
    };
    let (c, address) = collector().await;
    let stream = format!("{namespace}:export");
    let mut redis = lv_router::redis_connection(&url).await.unwrap();
    // An instance read a batch and died before sending it.
    let _: () = redis::cmd("XGROUP")
        .arg("CREATE")
        .arg(&stream)
        .arg("export:hook")
        .arg("$")
        .arg("MKSTREAM")
        .query_async(&mut redis)
        .await
        .unwrap();
    let lost = event(None);
    let _: String = redis::cmd("XADD")
        .arg(&stream)
        .arg("*")
        .arg("e")
        .arg(serde_json::to_string(&lost).unwrap())
        .query_async(&mut redis)
        .await
        .unwrap();
    let _: redis::Value = redis::cmd("XREADGROUP")
        .arg("GROUP")
        .arg("export:hook")
        .arg("doomed")
        .arg("COUNT")
        .arg(10)
        .arg("STREAMS")
        .arg(&stream)
        .arg(">")
        .query_async(&mut redis)
        .await
        .unwrap();

    let hub = ExportHub::new(settings(), Some((&url, &namespace)));
    hub.set(vec![webhook("hook", Owner::Instance, &format!("{address}/hook"), None)]);
    wait_until("it is taken over and sent", || ids_received(&c) == vec![lost.request_id]).await;
    // It is acknowledged just after it is sent.
    let mut pending = redis::Value::Nil;
    for _ in 0..100 {
        pending = redis::cmd("XPENDING").arg(&stream).arg("export:hook").query_async(&mut redis).await.unwrap();
        if matches!(&pending, redis::Value::Array(v) if v.first() == Some(&redis::Value::Int(0))) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(matches!(&pending, redis::Value::Array(v) if v.first() == Some(&redis::Value::Int(0))), "{pending:?}");
    let _: () = redis::cmd("DEL").arg(&stream).query_async(&mut redis).await.unwrap();
}

#[tokio::test]
async fn a_batch_being_retried_is_not_taken_over() {
    let Some((url, namespace)) = redis() else {
        eprintln!("skipping: LV_TEST_REDIS_URL is not set");
        return;
    };
    let (c, address) = collector().await;
    let one = ExportHub::new(settings(), Some((&url, &namespace)));
    let two = ExportHub::new(settings(), Some((&url, &namespace)));
    for hub in [&one, &two] {
        hub.set(vec![webhook("hook", Owner::Instance, &format!("{address}/hook"), None)]);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Down for longer than another instance waits before taking a batch over (one second).
    c.answers.lock().unwrap().extend([StatusCode::SERVICE_UNAVAILABLE; 3]);
    let sent = event(None);
    one.accept(std::slice::from_ref(&sent)).await;
    wait_until("it gets through", || ids_received(&c).contains(&sent.request_id)).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(ids_received(&c), vec![sent.request_id], "sent once, by whichever had it");
    let failed: u64 = [&one, &two].iter().map(|h| h.stats()[0].failed_attempts).sum();
    assert_eq!(failed, 3);
}

#[tokio::test]
async fn the_stream_keeps_only_what_some_destination_has_yet_to_read() {
    let Some((url, namespace)) = redis() else {
        eprintln!("skipping: LV_TEST_REDIS_URL is not set");
        return;
    };
    let (fast, a) = collector().await;
    let (slow, b) = collector().await;
    let hub = ExportHub::new(settings(), Some((&url, &namespace)));
    hub.set(vec![
        webhook("fast", Owner::Instance, &format!("{a}/hook"), None),
        webhook("slow", Owner::Instance, &format!("{b}/hook"), None),
    ]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stream = format!("{namespace}:export");
    let mut redis = lv_router::redis_connection(&url).await.unwrap();
    // The slow one takes its time over a first event, so that the next twenty are all in the stream
    // when it reads again and it holds them as one batch: read, and so past where its group stands,
    // but not yet sent.
    *slow.pause.lock().unwrap() = Some(Duration::from_millis(800));
    hub.accept(&[event(None)]).await;
    wait_until("the slow one is busy", || slow.pause.lock().unwrap().is_none()).await;
    // Then it is down for a while, holding that batch while it tries again.
    slow.answers.lock().unwrap().extend([StatusCode::SERVICE_UNAVAILABLE; 3]);
    hub.accept(&(0..20).map(|_| event(None)).collect::<Vec<_>>()).await;
    wait_until("the fast one has them all", || ids_received(&fast).len() == 21).await;
    wait_until("the slow one has its first", || ids_received(&slow).len() == 1).await;
    // Several trims pass while the slow one holds them: nothing it has yet to send goes.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(ids_received(&slow).len(), 1, "still down");
    let pending: redis::Value =
        redis::cmd("XPENDING").arg(&stream).arg("export:slow").query_async(&mut redis).await.unwrap();
    assert!(
        matches!(&pending, redis::Value::Array(v) if v.first() == Some(&redis::Value::Int(20))),
        "the slow one holds all twenty at once: {pending:?}"
    );
    let held: usize = redis::cmd("XLEN").arg(&stream).query_async(&mut redis).await.unwrap();
    assert_eq!(held, 20, "kept for the one still trying, and the first, sent to both, gone");
    // Once both have them, they go.
    wait_until("the slow one has them all", || ids_received(&slow).len() == 21).await;
    let mut left = usize::MAX;
    for _ in 0..40 {
        left = redis::cmd("XLEN").arg(&stream).query_async(&mut redis).await.unwrap();
        if left <= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(left <= 1, "read by both, so gone: {left} left");
    let backlog = hub.backlog().await;
    assert_eq!((backlog.get("fast"), backlog.get("slow")), (Some(&0), Some(&0)));
    let _: () = redis::cmd("DEL").arg(&stream).query_async(&mut redis).await.unwrap();
}

/// A redirect could take a request to an address the destination was not allowed to name.
#[tokio::test]
async fn a_redirect_is_not_followed() {
    let (c, address) = collector().await;
    let app = Router::new().route(
        "/hook",
        post(move || {
            let to = format!("{address}/hook");
            async move { (StatusCode::TEMPORARY_REDIRECT, [("location", to)]) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirecting = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let exporter = WebhookExporter::new(&format!("{redirecting}/hook"), &BTreeMap::new(), None).unwrap();
    let error = exporter.export(&[LogEvent::test_event()]).await.unwrap_err();
    assert!(!error.retryable && error.message.contains("307"), "{error:?}");
    assert!(c.received.lock().unwrap().is_empty(), "never reached where it pointed");
}

#[tokio::test]
async fn batches_land_in_azure_blob_storage_as_compressed_json_lines() {
    let (Ok(endpoint), Ok(account), Ok(key)) = (
        std::env::var("LV_TEST_AZURE_ENDPOINT"),
        std::env::var("LV_TEST_AZURE_ACCOUNT"),
        std::env::var("LV_TEST_AZURE_KEY"),
    ) else {
        eprintln!("skipping: LV_TEST_AZURE_ENDPOINT is not set (scripts/object-stores.sh up)");
        return;
    };
    let container = format!("logs{}", Uuid::new_v4().simple());
    let target = lv_cache::AzureTarget {
        account,
        container: container.clone(),
        endpoint: Some(endpoint.clone()),
        auth: lv_cache::AzureAuth::SharedKey(key.clone()),
        prefix: "requests".into(),
    };
    lv_cache::azure_create_container(&target).await.unwrap();
    let exporter = ObjectExporter::new("azure", lv_cache::azure_writer(&target).unwrap());
    let events = [LogEvent::test_event(), LogEvent::test_event()];
    exporter.export(&events).await.unwrap();
    exporter.export(&events).await.unwrap();
    // Counted through the cache's own client on the same prefix, whose removal of everything under
    // it says how many objects there were: one per batch.
    let reader = lv_cache::azure_cache(&target, u64::MAX, Duration::from_secs(3600)).unwrap();
    assert_eq!(reader.delete_prefix("").await.unwrap(), 2);
    // A write that cannot be made is a failure worth trying again, with nothing about where in it.
    let wrong =
        lv_cache::AzureTarget { auth: lv_cache::AzureAuth::SharedKey(base64_of("not the key")), ..target.clone() };
    let failing = ObjectExporter::new("azure", lv_cache::azure_writer(&wrong).unwrap());
    let error = failing.export(&events).await.unwrap_err();
    assert!(error.retryable && error.message.contains("403"), "{error:?}");
    assert!(!error.message.contains("127.0.0.1") && !error.message.contains(&container));
}

fn base64_of(text: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(text)
}
