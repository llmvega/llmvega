use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use lv_types::{ErrorKind, LvError};

use super::*;

fn dep(id: &str) -> (DeploymentInfo, ()) {
    (DeploymentInfo::new(id), ())
}

fn settings() -> RouterSettings {
    RouterSettings { retry_backoff: Duration::from_millis(1), seed: Some(7), ..Default::default() }
}

fn router(groups: Vec<(&str, Vec<(DeploymentInfo, ())>)>, s: RouterSettings) -> Router<()> {
    Router::new(groups.into_iter().map(|(n, d)| (n.to_string(), d)).collect(), s)
}

fn shared(
    groups: Vec<(&str, Vec<(DeploymentInfo, ())>)>,
    s: RouterSettings,
    backend: &Arc<MemoryBackend>,
) -> Router<()> {
    Router::with_backend(groups.into_iter().map(|(n, d)| (n.to_string(), d)).collect(), s, backend.clone())
}

/// Records which deployments were called; fails according to `fail(id, call_no)`.
#[derive(Clone, Default)]
struct Calls(Arc<Mutex<Vec<String>>>);

impl Calls {
    fn ids(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    fn count(&self, id: &str) -> usize {
        self.ids().iter().filter(|x| *x == id).count()
    }
}

async fn run_ctx(
    r: &Router<()>,
    model: &str,
    ctx: &RequestCtx,
    calls: &Calls,
    fail: impl Fn(&str, usize) -> Option<ErrorKind>,
) -> Result<ExecMeta, LvError> {
    let fail = &fail;
    r.execute(model, ctx, |d, _| {
        let calls = calls.clone();
        async move {
            let id = d.info.id.clone();
            let n = {
                let mut c = calls.0.lock().unwrap();
                c.push(id.clone());
                c.iter().filter(|x| **x == id).count()
            };
            match fail(&id, n) {
                Some(kind) => Err(LvError::new(kind, format!("{id} failed"))),
                None => Ok(id),
            }
        }
    })
    .await
    .map(|(_, meta)| meta)
}

async fn run(
    r: &Router<()>,
    model: &str,
    calls: &Calls,
    fail: impl Fn(&str, usize) -> Option<ErrorKind>,
) -> Result<ExecMeta, LvError> {
    run_ctx(r, model, &RequestCtx::default(), calls, fail).await
}

async fn snap(r: &Router<()>, id: &str) -> DeploymentSnapshot {
    r.status(id).await
}

async fn cooling(r: &Router<()>, id: &str) -> bool {
    snap(r, id).await.cooldown_remaining(now_ms()).is_some()
}

// ---------------------------------------------------------------------------------------------
// Strategies, order, retries, fallbacks
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn weighted_shuffle_follows_weights() {
    let mut heavy = DeploymentInfo::new("heavy");
    heavy.weight = 3;
    let r = router(vec![("m", vec![dep("light"), (heavy, ())])], settings());
    let calls = Calls::default();
    for _ in 0..4000 {
        run(&r, "m", &calls, |_, _| None).await.unwrap();
    }
    let share = calls.count("heavy") as f64 / 4000.0;
    assert!((0.70..0.80).contains(&share), "heavy share {share}");
}

#[tokio::test]
async fn round_robin_cycles() {
    let r = router(
        vec![("m", vec![dep("a"), dep("b"), dep("c")])],
        RouterSettings { strategy: Strategy::RoundRobin, ..settings() },
    );
    let calls = Calls::default();
    for _ in 0..6 {
        run(&r, "m", &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.ids(), vec!["a", "b", "c", "a", "b", "c"]);
}

#[tokio::test]
async fn lower_order_is_preferred_and_higher_order_is_the_backup() {
    let mut backup = DeploymentInfo::new("backup");
    backup.order = 1;
    let r = router(vec![("m", vec![dep("primary"), (backup, ())])], settings());
    let calls = Calls::default();
    for _ in 0..20 {
        run(&r, "m", &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.count("backup"), 0);
    let meta = run(&r, "m", &calls, |id, _| (id == "primary").then_some(ErrorKind::ServiceUnavailable)).await.unwrap();
    assert_eq!((meta.deployment_id.as_str(), meta.attempts), ("backup", 2));
}

#[tokio::test]
async fn deployments_added_at_run_time_join_the_files_groups_and_can_be_replaced() {
    let r = router(vec![("m", vec![dep("file")]), ("other", vec![dep("other-file")])], settings());
    // Behind the file's own deployment in order, so used only when it fails.
    let mut added = DeploymentInfo::new("model:1");
    added.order = 1;
    r.set_stored_groups(vec![("m".into(), vec![(added, ())]), ("new".into(), vec![dep("model:2")])]);
    let calls = Calls::default();
    let meta = run(&r, "m", &calls, |id, _| (id == "file").then_some(ErrorKind::ServiceUnavailable)).await.unwrap();
    assert_eq!(meta.deployment_id, "model:1");
    assert_eq!(run(&r, "new", &calls, |_, _| None).await.unwrap().deployment_id, "model:2");
    let mut names = r.group_names();
    names.sort();
    assert_eq!(names, ["m", "new", "other"]);
    assert_eq!(r.deployments_of("m").len(), 2);
    assert_eq!(r.deployments().len(), 4);

    // Replaced as a whole: the file's deployments stay, the old additions go.
    r.set_stored_groups(vec![("other".into(), vec![dep("model:3")])]);
    assert!(!r.has_model("new"));
    assert_eq!(r.deployments_of("m").iter().map(|d| d.info.id.as_str()).collect::<Vec<_>>(), ["file"]);
    assert_eq!(r.deployments_of("other").len(), 2);
    r.set_stored_groups(vec![]);
    assert_eq!(r.deployments().len(), 2, "back to exactly the file's");
}

#[tokio::test]
async fn retries_move_to_another_deployment() {
    let r =
        router(vec![("m", vec![dep("a"), dep("b")])], RouterSettings { strategy: Strategy::RoundRobin, ..settings() });
    let calls = Calls::default();
    let meta = run(&r, "m", &calls, |id, _| (id == "a").then_some(ErrorKind::InternalServer)).await.unwrap();
    assert_eq!(calls.ids(), vec!["a", "b"]);
    assert_eq!((meta.attempts, meta.deployment_id.as_str()), (2, "b"));
}

#[tokio::test]
async fn request_errors_are_not_retried_or_fallen_back() {
    let mut s = settings();
    s.fallbacks.insert("m".into(), vec!["other".into()]);
    let r = router(vec![("m", vec![dep("a"), dep("b")]), ("other", vec![dep("o")])], s);
    let calls = Calls::default();
    let err = run(&r, "m", &calls, |_, _| Some(ErrorKind::BadRequest)).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::BadRequest);
    assert_eq!(calls.ids().len(), 1);
}

#[tokio::test]
async fn retry_policy_per_error_class() {
    let mut s = RouterSettings { num_retries: 0, ..settings() };
    s.retry_policy.insert(ErrorKind::ServiceUnavailable, 3);
    let r = router(vec![("m", vec![dep("a")])], s);
    let calls = Calls::default();
    run(&r, "m", &calls, |_, n| (n <= 3).then_some(ErrorKind::ServiceUnavailable)).await.unwrap();
    assert_eq!(calls.ids().len(), 4, "ServiceUnavailable gets 3 retries");
    let calls = Calls::default();
    run(&r, "m", &calls, |_, _| Some(ErrorKind::Timeout)).await.unwrap_err();
    assert_eq!(calls.ids().len(), 1, "other errors keep num_retries = 0");
}

#[tokio::test]
async fn single_deployment_retries_with_backoff_until_success() {
    let r = router(vec![("m", vec![dep("a")])], settings());
    let calls = Calls::default();
    let meta = run(&r, "m", &calls, |_, n| (n <= 2).then_some(ErrorKind::ServiceUnavailable)).await.unwrap();
    assert_eq!(meta.attempts, 3);
}

#[tokio::test]
async fn generic_fallback_after_retries_are_exhausted() {
    let mut s = settings();
    s.fallbacks.insert("primary".into(), vec!["backup".into()]);
    let r = router(vec![("primary", vec![dep("p1"), dep("p2")]), ("backup", vec![dep("b1")])], s);
    let meta =
        run(&r, "primary", &Calls::default(), |id, _| id.starts_with('p').then_some(ErrorKind::ServiceUnavailable))
            .await
            .unwrap();
    assert_eq!((meta.model_group.as_str(), meta.attempts), ("backup", 4));
    assert_eq!(meta.fallbacks, vec!["backup"]);
}

#[tokio::test]
async fn fallback_list_is_chosen_by_error_class() {
    let mut s = settings();
    s.fallbacks.insert("m".into(), vec!["generic".into()]);
    s.context_window_fallbacks.insert("m".into(), vec!["big".into()]);
    let r = router(vec![("m", vec![dep("m1")]), ("generic", vec![dep("g1")]), ("big", vec![dep("big1")])], s);
    let calls = Calls::default();
    let meta = run(&r, "m", &calls, |id, _| (id == "m1").then_some(ErrorKind::ContextWindowExceeded)).await.unwrap();
    assert_eq!(meta.model_group, "big");
    let meta = run(&r, "m", &calls, |id, _| (id == "m1").then_some(ErrorKind::ContentPolicyViolation)).await.unwrap();
    assert_eq!(meta.model_group, "generic");
}

#[tokio::test]
async fn per_request_fallbacks_replace_configured_ones() {
    let mut s = RouterSettings { num_retries: 0, ..settings() };
    s.fallbacks.insert("m".into(), vec!["configured".into()]);
    let r = router(vec![("m", vec![dep("m1")]), ("configured", vec![dep("c1")]), ("chosen", vec![dep("x1")])], s);
    let ctx = RequestCtx { fallbacks: Some(vec!["chosen".into()]), ..Default::default() };
    let meta =
        run_ctx(&r, "m", &ctx, &Calls::default(), |id, _| (id == "m1").then_some(ErrorKind::Timeout)).await.unwrap();
    assert_eq!(meta.model_group, "chosen");
}

#[tokio::test]
async fn settings_changed_while_running_apply_to_the_next_request() {
    let r = router(
        vec![("m", vec![dep("m1")]), ("backup", vec![dep("b1")])],
        RouterSettings { num_retries: 0, ..settings() },
    );
    let fails = |id: &str, _| (id == "m1").then_some(ErrorKind::ServiceUnavailable);
    assert!(run(&r, "m", &Calls::default(), fails).await.is_err(), "no fallback yet");

    let mut changed = RouterSettings { num_retries: 0, timeout: Duration::from_secs(7), ..settings() };
    changed.fallbacks.insert("m".into(), vec!["backup".into()]);
    r.set_settings(changed);
    let seen = Arc::new(Mutex::new(None));
    let meta = r
        .execute("m", &RequestCtx::default(), |d, attempt| {
            let seen = seen.clone();
            async move {
                *seen.lock().unwrap() = Some(attempt.timeout);
                if d.info.id == "m1" { Err(LvError::new(ErrorKind::ServiceUnavailable, "down")) } else { Ok(()) }
            }
        })
        .await
        .unwrap()
        .1;
    assert_eq!(meta.model_group, "backup");
    assert_eq!(*seen.lock().unwrap(), Some(Duration::from_secs(7)), "each try carries the timeout in force");
    assert_eq!(r.settings().timeout, Duration::from_secs(7));
}

#[tokio::test]
async fn wildcard_groups_resolve_with_capture() {
    let r = router(
        vec![
            ("openai/*", vec![dep("wild")]),
            ("openai/gpt-4o", vec![dep("exact")]),
            ("openai/o*", vec![dep("o-series")]),
        ],
        settings(),
    );
    let captured = Arc::new(Mutex::new(HashMap::new()));
    for model in ["openai/gpt-4o", "openai/gpt-3.5", "openai/o3-mini"] {
        let captured = captured.clone();
        r.execute(model, &RequestCtx::default(), move |d, a| {
            let captured = captured.clone();
            async move {
                captured.lock().unwrap().insert(d.info.id.clone(), a.wildcard_capture.clone());
                Ok::<_, LvError>(())
            }
        })
        .await
        .unwrap();
    }
    let c = captured.lock().unwrap().clone();
    assert_eq!(
        (c["exact"].clone(), c["wild"].as_deref(), c["o-series"].as_deref()),
        (None, Some("gpt-3.5"), Some("3-mini"))
    );
    assert!(!r.has_model("anthropic/claude"));
    let err = run(&r, "nope", &Calls::default(), |_, _| None).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);
}

#[tokio::test]
async fn latency_based_uses_ttft_for_streams() {
    let r = router(
        vec![("m", vec![dep("a"), dep("b")])],
        RouterSettings { strategy: Strategy::LatencyBased, ..settings() },
    );
    let b = r.backend().clone();
    let now = now_ms();
    // `a` is fast overall but slow to first token; `b` the reverse.
    b.record_success("a", 100.0, false, now).await.unwrap();
    b.record_success("a", 900.0, true, now).await.unwrap();
    b.record_success("b", 800.0, false, now).await.unwrap();
    b.record_success("b", 50.0, true, now).await.unwrap();
    let calls = Calls::default();
    run(&r, "m", &calls, |_, _| None).await.unwrap();
    run_ctx(&r, "m", &RequestCtx { streaming: true, ..Default::default() }, &calls, |_, _| None).await.unwrap();
    assert_eq!(calls.ids(), vec!["a", "b"]);
}

#[tokio::test]
async fn usage_based_picks_least_loaded_by_tokens() {
    let r =
        router(vec![("m", vec![dep("a"), dep("b")])], RouterSettings { strategy: Strategy::UsageBased, ..settings() });
    r.record_tokens("a", 10_000).await;
    let calls = Calls::default();
    for _ in 0..5 {
        run(&r, "m", &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.count("b"), 5);
}

#[tokio::test]
async fn cost_based_picks_the_cheapest_priced_deployment() {
    let r = router(
        vec![("m", vec![dep("dear"), dep("cheap"), dep("unpriced")])],
        RouterSettings { strategy: Strategy::CostBased, ..settings() },
    );
    // With nothing priced it spreads the load like simple-shuffle.
    let calls = Calls::default();
    for _ in 0..40 {
        run(&r, "m", &calls, |_, _| None).await.unwrap();
    }
    assert!(calls.count("dear") > 0 && calls.count("cheap") > 0 && calls.count("unpriced") > 0, "{:?}", calls.ids());
    let prices: HashMap<&str, f64> = [("dear", 3e-5), ("cheap", 1e-6)].into();
    r.set_cost_fn(Arc::new(move |d: &Deployment<()>| prices.get(d.info.id.as_str()).copied()));
    let calls = Calls::default();
    for _ in 0..10 {
        run(&r, "m", &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.count("cheap"), 10, "{:?}", calls.ids());
    // When the cheapest fails, the retry goes to the next cheapest that is priced.
    let calls = Calls::default();
    run(&r, "m", &calls, |id, _| (id == "cheap").then_some(ErrorKind::ServiceUnavailable)).await.unwrap();
    assert_eq!(calls.ids(), vec!["cheap", "dear"]);
}

// ---------------------------------------------------------------------------------------------
// Circuit breakers
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn rate_limited_deployment_opens_immediately() {
    let r =
        router(vec![("m", vec![dep("a"), dep("b")])], RouterSettings { strategy: Strategy::RoundRobin, ..settings() });
    let calls = Calls::default();
    run(&r, "m", &calls, |id, _| (id == "a").then_some(ErrorKind::RateLimit)).await.unwrap();
    assert!(cooling(&r, "a").await);
    for _ in 0..10 {
        run(&r, "m", &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.count("a"), 1, "{:?}", calls.ids());
}

#[tokio::test]
async fn allowed_fails_policy_per_error_class() {
    let mut s = RouterSettings { allowed_fails: 5, num_retries: 0, strategy: Strategy::RoundRobin, ..settings() };
    s.allowed_fails_policy.insert(ErrorKind::Timeout, 0);
    let r = router(vec![("m", vec![dep("a"), dep("b")])], s);
    run(&r, "m", &Calls::default(), |id, _| (id == "a").then_some(ErrorKind::InternalServer)).await.unwrap_err();
    assert!(!cooling(&r, "a").await, "one 500 is within allowed_fails = 5");
    let _ = run(&r, "m", &Calls::default(), |_, _| None).await; // b
    run(&r, "m", &Calls::default(), |id, _| (id == "a").then_some(ErrorKind::Timeout)).await.unwrap_err();
    assert!(cooling(&r, "a").await, "timeouts tolerate none");
}

#[tokio::test]
async fn breaker_half_open_probe_then_close_or_reopen() {
    let s = RouterSettings {
        cooldown: Duration::from_millis(60),
        max_cooldown: Duration::from_secs(5),
        strategy: Strategy::RoundRobin,
        ..settings()
    };
    let r = router(vec![("m", vec![dep("a"), dep("b")])], s);
    run(&r, "m", &Calls::default(), |id, _| (id == "a").then_some(ErrorKind::RateLimit)).await.unwrap();
    assert_eq!(snap(&r, "a").await.breaker, BreakerState::Open);
    tokio::time::sleep(Duration::from_millis(80)).await;
    // The probe fails: the breaker reopens with a doubled cooldown.
    let calls = Calls::default();
    let only_a = |id: &str, _| (id == "a").then_some(ErrorKind::ServiceUnavailable);
    for _ in 0..2 {
        let _ = run(&r, "m", &calls, only_a).await;
    }
    let s1 = snap(&r, "a").await;
    assert_eq!(s1.breaker, BreakerState::Open);
    let remaining = s1.cooldown_remaining(now_ms()).unwrap();
    assert!(remaining > Duration::from_millis(80) && remaining <= Duration::from_millis(120), "{remaining:?}");
    tokio::time::sleep(Duration::from_millis(130)).await;
    // The next probe succeeds: closed again.
    for _ in 0..2 {
        run(&r, "m", &Calls::default(), |_, _| None).await.unwrap();
    }
    assert_eq!(snap(&r, "a").await.breaker, BreakerState::Closed);
}

#[tokio::test]
async fn only_deployment_never_opens_and_all_open_reports_retry_after() {
    let r = router(
        vec![("solo", vec![dep("s")]), ("m", vec![dep("a"), dep("b")])],
        RouterSettings { num_retries: 1, ..settings() },
    );
    for _ in 0..5 {
        let _ = run(&r, "solo", &Calls::default(), |_, _| Some(ErrorKind::RateLimit)).await;
    }
    assert_eq!(snap(&r, "s").await.breaker, BreakerState::Closed);
    run(&r, "m", &Calls::default(), |_, _| Some(ErrorKind::RateLimit)).await.unwrap_err();
    let err = run(&r, "m", &Calls::default(), |_, _| None).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::NoDeploymentsAvailable);
    assert!(err.retry_after.is_some());
}

// ---------------------------------------------------------------------------------------------
// Pre-call checks, health, capacity and queueing
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn context_window_precheck_skips_small_deployments_and_falls_back() {
    let mut small = DeploymentInfo::new("small");
    small.max_input_tokens = Some(1000);
    let mut large = DeploymentInfo::new("large");
    large.max_input_tokens = Some(100_000);
    let mut s = settings();
    s.context_window_fallbacks.insert("tiny".into(), vec!["roomy".into()]);
    let mut tiny_only = DeploymentInfo::new("tiny1");
    tiny_only.max_input_tokens = Some(500);
    let r = router(
        vec![("m", vec![(small, ()), (large, ())]), ("tiny", vec![(tiny_only, ())]), ("roomy", vec![dep("roomy1")])],
        s,
    );
    let ctx = RequestCtx { estimated_input_tokens: 5000, ..Default::default() };
    let calls = Calls::default();
    for _ in 0..10 {
        run_ctx(&r, "m", &ctx, &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.count("small"), 0);
    let calls = Calls::default();
    let meta = run_ctx(&r, "tiny", &ctx, &calls, |_, _| None).await.unwrap();
    assert_eq!(meta.model_group, "roomy");
    assert_eq!(calls.count("tiny1"), 0, "no upstream call that is bound to fail");
}

#[tokio::test]
async fn tag_based_routing() {
    let tagged = |id: &str, tags: &[&str]| {
        let mut d = DeploymentInfo::new(id);
        d.tags = tags.iter().map(|t| t.to_string()).collect();
        (d, ())
    };
    let r = router(
        vec![("m", vec![tagged("eu", &["eu"]), tagged("us", &["us", "default"]), tagged("free", &["free"])])],
        RouterSettings { enable_tag_filtering: true, ..settings() },
    );
    let calls = Calls::default();
    for _ in 0..5 {
        run_ctx(&r, "m", &RequestCtx { tags: vec!["eu".into()], ..Default::default() }, &calls, |_, _| None)
            .await
            .unwrap();
        run(&r, "m", &calls, |_, _| None).await.unwrap();
    }
    assert_eq!((calls.count("eu"), calls.count("us"), calls.count("free")), (5, 5, 0));
    let err = run_ctx(&r, "m", &RequestCtx { tags: vec!["apac".into()], ..Default::default() }, &calls, |_, _| None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::NoDeploymentsAvailable);
}

#[tokio::test]
async fn unhealthy_deployments_are_skipped_unless_all_are_unhealthy() {
    let r = router(vec![("m", vec![dep("a"), dep("b")])], RouterSettings { exclude_unhealthy: true, ..settings() });
    let down = HealthStatus { healthy: false, checked_at_ms: now_ms(), latency_ms: None, error: Some("down".into()) };
    r.set_health("a", down.clone()).await;
    let calls = Calls::default();
    for _ in 0..10 {
        run(&r, "m", &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.count("a"), 0);
    r.set_health("b", down).await;
    run(&r, "m", &calls, |_, _| None).await.unwrap();
}

#[tokio::test]
async fn rpm_limits_spill_over_and_then_reject_with_rate_limit() {
    let mut a = DeploymentInfo::new("a");
    a.rpm = Some(1);
    let mut b = DeploymentInfo::new("b");
    b.rpm = Some(1);
    b.order = 1;
    let r = router(vec![("m", vec![(a, ()), (b, ())])], settings());
    let calls = Calls::default();
    run(&r, "m", &calls, |_, _| None).await.unwrap();
    run(&r, "m", &calls, |_, _| None).await.unwrap();
    assert_eq!(calls.ids(), vec!["a", "b"]);
    let err = run(&r, "m", &calls, |_, _| None).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::RateLimit);
}

/// Holds a deployment busy until the returned sender fires.
async fn hold(
    r: &Arc<Router<()>>,
    model: &'static str,
    priority: Option<i32>,
) -> (tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<Result<(String, ExecMeta), LvError>>) {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let rx = Arc::new(tokio::sync::Mutex::new(Some(rx)));
    let r2 = r.clone();
    let h = tokio::spawn(async move {
        r2.execute(model, &RequestCtx { priority, ..Default::default() }, move |d, _| {
            let rx = rx.clone();
            async move {
                if let Some(rx) = rx.lock().await.take() {
                    rx.await.ok();
                }
                Ok::<_, LvError>(d.info.id.clone())
            }
        })
        .await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    (tx, h)
}

#[tokio::test]
async fn requests_queue_for_capacity_in_priority_order() {
    let mut a = DeploymentInfo::new("a");
    a.max_parallel = Some(1);
    let r = Arc::new(router(vec![("m", vec![(a, ())])], settings()));
    let (release, busy) = hold(&r, "m", None).await;
    // Without a priority or queue timeout, a full group fails fast.
    let err = run(&r, "m", &Calls::default(), |_, _| None).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::RateLimit);

    let order = Arc::new(Mutex::new(Vec::new()));
    let spawn = |prio: i32, label: &'static str| {
        let r = r.clone();
        let order = order.clone();
        tokio::spawn(async move {
            r.execute("m", &RequestCtx { priority: Some(prio), ..Default::default() }, move |_, _| {
                let order = order.clone();
                async move {
                    order.lock().unwrap().push(label);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    Ok::<_, LvError>(())
                }
            })
            .await
            .map(|(_, m)| m)
        })
    };
    let low = spawn(10, "low");
    tokio::time::sleep(Duration::from_millis(10)).await;
    let high = spawn(1, "high");
    tokio::time::sleep(Duration::from_millis(30)).await;
    release.send(()).unwrap();
    busy.await.unwrap().unwrap();
    let (low, high) = (low.await.unwrap().unwrap(), high.await.unwrap().unwrap());
    assert_eq!(*order.lock().unwrap(), vec!["high", "low"], "the urgent request is served first");
    assert!(high.queued > Duration::ZERO && low.queued > high.queued);
}

#[tokio::test]
async fn least_busy_counts_held_leases() {
    let r = Arc::new(router(
        vec![("m", vec![dep("a"), dep("b")])],
        RouterSettings { strategy: Strategy::LeastBusy, ..settings() },
    ));
    let (_, _, lease) = r
        .execute_leased("m", &RequestCtx::default(), |d, _| async move { Ok::<_, LvError>(d.info.id.clone()) })
        .await
        .unwrap();
    let busy = lease_id(&r).await;
    let calls = Calls::default();
    for _ in 0..5 {
        run(&r, "m", &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.count(&busy), 0, "a held lease keeps the deployment busy (e.g. an open stream)");
    drop(lease);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(snap(&r, &busy).await.in_flight, 0);
}

#[tokio::test]
async fn a_group_at_capacity_falls_back() {
    let one = DeploymentInfo { max_parallel: Some(1), ..DeploymentInfo::new("a") };
    let r = router(
        vec![("m", vec![(one, ())]), ("spare", vec![dep("b")])],
        RouterSettings { fallbacks: [("m".to_string(), vec!["spare".to_string()])].into(), ..settings() },
    );
    let (_, _, lease) = r
        .execute_leased("m", &RequestCtx::default(), |d, _| async move { Ok::<_, LvError>(d.info.id.clone()) })
        .await
        .unwrap();
    let calls = Calls::default();
    let meta = run(&r, "m", &calls, |_, _| None).await.unwrap();
    assert_eq!(calls.ids(), vec!["b"]);
    assert_eq!(meta.fallbacks, vec!["spare"]);
    drop(lease);
}

async fn lease_id(r: &Router<()>) -> String {
    for id in ["a", "b"] {
        if r.status(id).await.in_flight == 1 {
            return id.into();
        }
    }
    panic!("no lease held")
}

// ---------------------------------------------------------------------------------------------
// Several gateway instances sharing one backend
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn instances_share_breakers_limits_round_robin_and_health() {
    let backend = Arc::new(MemoryBackend::default());
    let mut a = DeploymentInfo::new("a");
    a.rpm = Some(2);
    let groups = || vec![("m", vec![(a.clone(), ()), dep("b")])];
    let rr = RouterSettings { strategy: Strategy::RoundRobin, ..settings() };
    let one = shared(groups(), rr.clone(), &backend);
    let two = shared(groups(), rr, &backend);

    // Round-robin is global: alternating instances still alternate deployments.
    let calls = Calls::default();
    for i in 0..4 {
        run(if i % 2 == 0 { &one } else { &two }, "m", &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.ids(), vec!["a", "b", "a", "b"]);
    // `a` used its rpm = 2 through two different instances: neither picks it now.
    let calls = Calls::default();
    for r in [&one, &two] {
        run(r, "m", &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.count("a"), 0);

    // A breaker opened by one instance is honoured by the other.
    let backend2 = Arc::new(MemoryBackend::default());
    let x = shared(vec![("m", vec![dep("p"), dep("q")])], settings(), &backend2);
    let y = shared(vec![("m", vec![dep("p"), dep("q")])], settings(), &backend2);
    let _ = run(&x, "m", &Calls::default(), |id, _| (id == "p").then_some(ErrorKind::RateLimit)).await;
    let calls = Calls::default();
    for _ in 0..10 {
        run(&y, "m", &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.count("p"), 0);
}

#[tokio::test]
async fn instances_share_state_through_redis() {
    let Ok(url) = std::env::var("LV_TEST_REDIS_URL") else {
        eprintln!("skipping: LV_TEST_REDIS_URL not set");
        return;
    };
    let ns = format!("lvtest-router-{}", std::process::id());
    let connect =
        || async { Arc::new(RedisBackend::connect(&url, &ns).await.expect("redis")) as Arc<dyn StateBackend> };
    let mut a = DeploymentInfo::new("a");
    a.rpm = Some(2);
    let groups = || vec![("m".to_string(), vec![(a.clone(), ()), dep("b")])];
    let rr = RouterSettings { strategy: Strategy::RoundRobin, ..settings() };
    let one = Router::with_backend(groups(), rr.clone(), connect().await);
    let two = Router::with_backend(groups(), rr, connect().await);
    let calls = Calls::default();
    for i in 0..4 {
        run(if i % 2 == 0 { &one } else { &two }, "m", &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.ids(), vec!["a", "b", "a", "b"], "round-robin cursor is shared");
    let calls = Calls::default();
    for r in [&one, &two] {
        run(r, "m", &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.count("a"), 0, "rpm used through both instances");

    let x = Router::with_backend(vec![("n".to_string(), vec![dep("p"), dep("q")])], settings(), connect().await);
    let y = Router::with_backend(vec![("n".to_string(), vec![dep("p"), dep("q")])], settings(), connect().await);
    let _ = run(&x, "n", &Calls::default(), |id, _| (id == "p").then_some(ErrorKind::RateLimit)).await;
    assert_eq!(snap(&y, "p").await.breaker, BreakerState::Open, "breaker visible to the other instance");
    let calls = Calls::default();
    for _ in 0..10 {
        run(&y, "n", &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.count("p"), 0);
}

#[test]
fn model_access_requires_every_list() {
    let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(ModelAccess::unrestricted().allows("anything"));
    assert!(ModelAccess::unrestricted().and(vec![]).allows("anything"), "an empty allow-list means no limit");
    assert!(!ModelAccess::unrestricted().exactly(vec![]).allows("anything"), "an empty intersection allows nothing");
    let both = ModelAccess::unrestricted().and(list(&["gpt", "openai/*"])).and(list(&["openai/gpt-4o", "gpt"]));
    assert!(both.allows("gpt") && both.allows("openai/gpt-4o"));
    assert!(!both.allows("openai/o1"), "on the first list only");
    assert!(!both.allows("claude"));
}

// ---------------------------------------------------------------------------------------------
// Who may reach what: wildcards, team groups, regions, withheld and chosen deployments
// ---------------------------------------------------------------------------------------------

#[test]
fn wildcards_match_only_names_that_begin_with_their_prefix() {
    assert!(model_matches("openai/*", "openai/gpt-4o"));
    assert!(!model_matches("openai/*", "anthropic/claude"));
    assert!(!model_matches("gpt", "gpt-4o"), "without `*` the name must be the same");
}

#[tokio::test]
async fn a_teams_own_group_is_reached_only_by_that_team_and_answers_like_a_missing_model() {
    let r = router(vec![("public", vec![dep("p1")])], settings());
    let mut s = settings();
    s.fallbacks.insert("public".into(), vec!["team:t1/own".into()]);
    r.set_settings(s);
    r.set_private_groups(vec![("team:t1/own".into(), vec![dep("own1")])]);
    let calls = Calls::default();
    let mine = RequestCtx {
        access: ModelAccess::unrestricted().in_team("t1", Arc::new(["own".to_string()].into())),
        ..Default::default()
    };
    let meta = run_ctx(&r, "own", &mine, &calls, |_, _| None).await.unwrap();
    assert_eq!(meta.model_group, "team:t1/own");
    for access in [ModelAccess::unrestricted(), ModelAccess::unrestricted().in_team("t2", Arc::default())] {
        let ctx = RequestCtx { access, ..Default::default() };
        let err = run_ctx(&r, "team:t1/own", &ctx, &calls, |_, _| None).await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotFound, "another caller is told it does not exist");
        assert!(!ctx.access.allows("team:t1/own"));
        // Nor is it reached as a fallback.
        let err = run_ctx(&r, "public", &ctx, &calls, |_, _| Some(ErrorKind::ServiceUnavailable)).await.unwrap_err();
        assert!(err.origin.unwrap().fallbacks.is_empty());
    }
    assert_eq!(calls.count("own1"), 1, "only the team's own request used it");
}

#[tokio::test]
async fn callers_limited_to_regions_are_never_served_outside_them() {
    let region = |id: &str, r: Option<&str>| {
        let mut d = DeploymentInfo::new(id);
        d.region = r.map(String::from);
        (d, ())
    };
    let r = router(
        vec![("m", vec![region("us", Some("us-east")), region("eu", Some("eu-west")), region("none", None)])],
        settings(),
    );
    let calls = Calls::default();
    let eu = RequestCtx { access: ModelAccess::unrestricted().in_regions(vec!["eu-*".into()]), ..Default::default() };
    for _ in 0..20 {
        run_ctx(&r, "m", &eu, &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.count("eu"), 20, "a deployment with no region is outside every region too");
    let ap = RequestCtx { access: ModelAccess::unrestricted().in_regions(vec!["ap-*".into()]), ..Default::default() };
    let err = run_ctx(&r, "m", &ap, &calls, |_, _| None).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::NoDeploymentsAvailable);
    assert_eq!(calls.ids().len(), 20);
}

#[tokio::test]
async fn withheld_deployments_are_skipped_and_when_all_are_the_request_falls_back() {
    let mut s = settings();
    s.fallbacks.insert("m".into(), vec!["backup".into()]);
    let r = router(vec![("m", vec![dep("a"), dep("b")]), ("backup", vec![dep("c")])], s);
    let calls = Calls::default();
    let some =
        RequestCtx { access: ModelAccess::unrestricted().withholding(["a".to_string()].into()), ..Default::default() };
    for _ in 0..10 {
        run_ctx(&r, "m", &some, &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.count("b"), 10);
    let all = RequestCtx {
        access: ModelAccess::unrestricted().withholding(["a".to_string(), "b".to_string()].into()),
        ..Default::default()
    };
    let meta = run_ctx(&r, "m", &all, &calls, |_, _| None).await.unwrap();
    assert_eq!(meta.model_group, "backup", "deployments out of budget send the request elsewhere");
}

#[tokio::test]
async fn a_routing_plugins_choice_of_deployments_is_kept() {
    let r = router(vec![("m", vec![dep("a"), dep("b"), dep("c")])], settings());
    let calls = Calls::default();
    let ctx =
        RequestCtx { access: ModelAccess::unrestricted().preferring("m", vec!["c".into()]), ..Default::default() };
    for _ in 0..10 {
        run_ctx(&r, "m", &ctx, &calls, |_, _| None).await.unwrap();
    }
    assert_eq!(calls.count("c"), 10);

    // When the one chosen is full, the request waits or is refused; it does not go to the others.
    let mut full = DeploymentInfo::new("full");
    full.rpm = Some(1);
    let r = router(vec![("m", vec![dep("a"), (full, ())])], settings());
    let calls = Calls::default();
    let ctx =
        RequestCtx { access: ModelAccess::unrestricted().preferring("m", vec!["full".into()]), ..Default::default() };
    run_ctx(&r, "m", &ctx, &calls, |_, _| None).await.unwrap();
    assert!(run_ctx(&r, "m", &ctx, &calls, |_, _| None).await.is_err());
    assert_eq!(calls.ids(), vec!["full"]);
}

#[tokio::test]
async fn a_deployment_past_its_tokens_per_minute_is_skipped() {
    let mut a = DeploymentInfo::new("a");
    a.tpm = Some(100);
    let mut b = DeploymentInfo::new("b");
    b.order = 1;
    let r = router(vec![("m", vec![(a, ()), (b, ())])], settings());
    let calls = Calls::default();
    run(&r, "m", &calls, |_, _| None).await.unwrap();
    r.record_tokens("a", 100).await;
    run(&r, "m", &calls, |_, _| None).await.unwrap();
    assert_eq!(calls.ids(), vec!["a", "b"]);
}

// ---------------------------------------------------------------------------------------------
// Backoff, retries and fallbacks
// ---------------------------------------------------------------------------------------------

#[test]
fn backoff_doubles_is_capped_and_waits_at_least_as_long_as_the_provider_asks() {
    let s = RouterSettings {
        retry_backoff: Duration::from_millis(100),
        max_backoff: Duration::from_secs(1),
        seed: Some(7),
        ..Default::default()
    };
    let r = router(vec![("m", vec![dep("a")])], s);
    let ms = Duration::from_millis;
    for _ in 0..20 {
        assert!((ms(50)..=ms(100)).contains(&r.backoff(1, None)));
        assert!((ms(200)..=ms(400)).contains(&r.backoff(3, None)));
        assert!((ms(500)..=ms(1000)).contains(&r.backoff(10, None)), "capped, then jittered");
        assert!(r.backoff(1, Some(ms(700))) >= ms(700), "Retry-After is a minimum");
        assert_eq!(r.backoff(1, Some(Duration::from_secs(60))), ms(1000), "but never beyond the cap");
    }
}

#[tokio::test]
async fn failures_that_retrying_cannot_fix_are_not_retried_on_the_only_deployment() {
    let r = router(vec![("m", vec![dep("a")])], RouterSettings { num_retries: 3, ..settings() });
    let calls = Calls::default();
    let err = run(&r, "m", &calls, |_, _| Some(ErrorKind::Authentication)).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Authentication);
    assert_eq!(calls.count("a"), 1);
}

#[tokio::test]
async fn default_fallbacks_apply_to_groups_without_their_own() {
    let s = RouterSettings { num_retries: 0, default_fallbacks: vec!["backup".into()], ..settings() };
    let r = router(vec![("m", vec![dep("m1")]), ("backup", vec![dep("b1")])], s);
    let meta = run(&r, "m", &Calls::default(), |id, _| (id == "m1").then_some(ErrorKind::Timeout)).await.unwrap();
    assert_eq!(meta.model_group, "backup");
}

#[tokio::test]
async fn content_policy_failures_use_their_own_fallbacks() {
    let mut s = RouterSettings { num_retries: 0, ..settings() };
    s.fallbacks.insert("m".into(), vec!["generic".into()]);
    s.content_policy_fallbacks.insert("m".into(), vec!["lenient".into()]);
    let r = router(vec![("m", vec![dep("m1")]), ("generic", vec![dep("g1")]), ("lenient", vec![dep("l1")])], s);
    let meta = run(&r, "m", &Calls::default(), |id, _| (id == "m1").then_some(ErrorKind::ContentPolicyViolation))
        .await
        .unwrap();
    assert_eq!(meta.model_group, "lenient");
}

#[tokio::test]
async fn fallbacks_the_caller_may_not_use_are_skipped() {
    let mut s = RouterSettings { num_retries: 0, ..settings() };
    s.fallbacks.insert("m".into(), vec!["other".into()]);
    let r = router(vec![("m", vec![dep("m1")]), ("other", vec![dep("o1")])], s);
    let calls = Calls::default();
    let ctx = RequestCtx { access: ModelAccess::unrestricted().and(vec!["m".into()]), ..Default::default() };
    let err = run_ctx(&r, "m", &ctx, &calls, |id, _| (id == "m1").then_some(ErrorKind::Timeout)).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout);
    assert_eq!(calls.count("o1"), 0);
}

#[tokio::test]
async fn no_more_fallbacks_are_tried_than_allowed() {
    let mut s = RouterSettings { num_retries: 0, max_fallbacks: 1, ..settings() };
    s.fallbacks.insert("m".into(), vec!["f1".into(), "f2".into()]);
    let r = router(vec![("m", vec![dep("m1")]), ("f1", vec![dep("f1a")]), ("f2", vec![dep("f2a")])], s);
    let calls = Calls::default();
    run(&r, "m", &calls, |id, _| (id != "f2a").then_some(ErrorKind::Timeout)).await.unwrap_err();
    assert_eq!(calls.count("f2a"), 0);
}
