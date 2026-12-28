//! Routing state behind a backend interface (ARCHITECTURE.md §5.4, §8).
//!
//! Every gateway instance that shares a backend shares cooldowns, circuit breakers, in-flight
//! counts, latency, per-minute usage, round-robin cursors and health. [`MemoryBackend`] serves a
//! single instance (and tests that simulate several instances by sharing one); the Redis backend
//! serves real multi-instance deployments with the same semantics.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

pub(crate) const LATENCY_ALPHA: f64 = 0.3;
pub(crate) const FAILURE_WINDOW_MS: u64 = 60_000;
/// In-flight leases expire on their own, so a crashed instance cannot hold capacity forever.
pub(crate) const LEASE_TTL_MS: u64 = 15 * 60_000;

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Circuit-breaker state of a deployment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakerState {
    #[default]
    Closed,
    /// Cooling down until `open_until_ms`.
    Open,
    /// Cooldown elapsed; a limited number of probe requests decide whether to close or reopen.
    HalfOpen,
}

/// Result of the latest health check.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthStatus {
    pub healthy: bool,
    pub checked_at_ms: u64,
    pub latency_ms: Option<f64>,
    pub error: Option<String>,
}

/// Point-in-time view of one deployment.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct DeploymentSnapshot {
    pub in_flight: u32,
    pub latency_ms: Option<f64>,
    pub ttft_ms: Option<f64>,
    pub breaker: BreakerState,
    pub open_until_ms: u64,
    pub probes_in_flight: u32,
    pub recent_failures: u32,
    pub minute_requests: u64,
    pub minute_tokens: u64,
    pub health: Option<HealthStatus>,
}

impl DeploymentSnapshot {
    /// Whether the breaker admits a request now (closed, or cooldown over with a probe slot free).
    pub fn admits(&self, now: u64, max_probes: u32) -> bool {
        match self.breaker {
            BreakerState::Closed => true,
            BreakerState::Open | BreakerState::HalfOpen => {
                self.open_until_ms <= now && self.probes_in_flight < max_probes
            }
        }
    }

    pub fn cooldown_remaining(&self, now: u64) -> Option<Duration> {
        (self.breaker != BreakerState::Closed && self.open_until_ms > now)
            .then(|| Duration::from_millis(self.open_until_ms - now))
    }
}

/// How a failure affects the breaker.
#[derive(Debug, Clone, Copy)]
pub struct FailurePolicy {
    /// Open immediately (401/404/429-class errors).
    pub immediate: bool,
    /// Failures per minute tolerated before opening.
    pub allowed_fails: u32,
    pub cooldown: Duration,
    pub max_cooldown: Duration,
    /// Upstream `Retry-After`, which lengthens the cooldown.
    pub retry_after: Option<Duration>,
    /// Deployments in the group; a group's only deployment never opens.
    pub group_size: usize,
}

/// How an attempt ended, for [`StateBackend::complete`].
#[derive(Debug, Clone, Copy)]
pub enum Outcome {
    /// `ttft` marks streaming latency (time to first token).
    Success {
        latency_ms: f64,
        ttft: bool,
    },
    Failure(FailurePolicy),
    /// Ended without saying anything about deployment health (e.g. a bad request).
    Neutral,
}

pub trait StateBackend: Send + Sync {
    fn snapshot<'a>(&'a self, ids: &'a [String], now: u64) -> BackendFuture<'a, Vec<DeploymentSnapshot>>;
    /// Starts a request; also claims a probe slot when the breaker is past its cooldown.
    fn acquire<'a>(&'a self, id: &'a str, lease: u64, now: u64) -> BackendFuture<'a, ()>;
    fn release<'a>(&'a self, id: &'a str, lease: u64) -> BackendFuture<'a, ()>;
    /// `ttft` marks streaming latency (time to first token), tracked separately.
    fn record_success<'a>(&'a self, id: &'a str, latency_ms: f64, ttft: bool, now: u64) -> BackendFuture<'a, ()>;
    fn record_failure<'a>(&'a self, id: &'a str, policy: FailurePolicy, now: u64) -> BackendFuture<'a, ()>;
    /// An attempt that ended without saying anything about deployment health (e.g. a bad
    /// request); frees its probe slot.
    fn record_neutral<'a>(&'a self, id: &'a str) -> BackendFuture<'a, ()>;
    fn record_usage<'a>(&'a self, id: &'a str, requests: u64, tokens: u64, now: u64) -> BackendFuture<'a, ()>;
    fn next_round_robin<'a>(&'a self, group: &'a str) -> BackendFuture<'a, u64>;
    fn set_health<'a>(&'a self, id: &'a str, health: HealthStatus) -> BackendFuture<'a, ()>;

    /// Records an attempt's end in one step: counts the request, applies the outcome and,
    /// when `release` is set, frees the lease. Backends override this to make it one round trip.
    fn complete<'a>(
        &'a self,
        id: &'a str,
        lease: u64,
        outcome: Outcome,
        release: bool,
        now: u64,
    ) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            self.record_usage(id, 1, 0, now).await?;
            match outcome {
                Outcome::Success { latency_ms, ttft } => self.record_success(id, latency_ms, ttft, now).await?,
                Outcome::Failure(p) => self.record_failure(id, p, now).await?,
                Outcome::Neutral => self.record_neutral(id).await?,
            }
            if release {
                self.release(id, lease).await?;
            }
            Ok(())
        })
    }
}

pub(crate) fn minute_of(now: u64) -> u64 {
    now / 60_000
}

pub(crate) fn ewma(prev: Option<f64>, sample: f64) -> f64 {
    match prev {
        Some(p) => p * (1.0 - LATENCY_ALPHA) + sample * LATENCY_ALPHA,
        None => sample,
    }
}

// ---------------------------------------------------------------------------------------------
// In-memory backend
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default)]
struct DepState {
    leases: HashMap<u64, u64>,
    latency: Option<f64>,
    ttft: Option<f64>,
    failures: VecDeque<u64>,
    breaker: BreakerState,
    open_until: u64,
    cooldown_ms: u64,
    probes: u32,
    minute: u64,
    minute_requests: u64,
    minute_tokens: u64,
    health: Option<HealthStatus>,
}

impl DepState {
    fn roll(&mut self, now: u64) {
        let m = minute_of(now);
        if self.minute != m {
            self.minute = m;
            self.minute_requests = 0;
            self.minute_tokens = 0;
        }
        while self.failures.front().is_some_and(|t| now.saturating_sub(*t) > FAILURE_WINDOW_MS) {
            self.failures.pop_front();
        }
        self.leases.retain(|_, expiry| *expiry > now);
    }

    fn open(&mut self, now: u64, cooldown_ms: u64) {
        self.breaker = BreakerState::Open;
        self.cooldown_ms = cooldown_ms;
        self.open_until = now + cooldown_ms;
    }
}

/// Process-local backend. Cloning the `Arc` around it shares state between router instances.
#[derive(Debug, Default)]
pub struct MemoryBackend {
    deps: Mutex<HashMap<String, DepState>>,
    rr: Mutex<HashMap<String, AtomicU64>>,
}

impl MemoryBackend {
    fn with<R>(&self, id: &str, now: Option<u64>, f: impl FnOnce(&mut DepState) -> R) -> R {
        let mut deps = self.deps.lock().unwrap();
        let d = deps.entry(id.to_string()).or_default();
        if let Some(now) = now {
            d.roll(now);
        }
        f(d)
    }
}

fn ready<T: Send + 'static>(v: T) -> BackendFuture<'static, T> {
    Box::pin(std::future::ready(Ok(v)))
}

impl StateBackend for MemoryBackend {
    fn snapshot<'a>(&'a self, ids: &'a [String], now: u64) -> BackendFuture<'a, Vec<DeploymentSnapshot>> {
        let snaps = ids
            .iter()
            .map(|id| {
                self.with(id, Some(now), |d| DeploymentSnapshot {
                    in_flight: d.leases.len() as u32,
                    latency_ms: d.latency,
                    ttft_ms: d.ttft,
                    breaker: d.breaker,
                    open_until_ms: d.open_until,
                    probes_in_flight: d.probes,
                    recent_failures: d.failures.len() as u32,
                    minute_requests: d.minute_requests,
                    minute_tokens: d.minute_tokens,
                    health: d.health.clone(),
                })
            })
            .collect();
        ready(snaps)
    }

    fn acquire<'a>(&'a self, id: &'a str, lease: u64, now: u64) -> BackendFuture<'a, ()> {
        self.with(id, Some(now), |d| {
            d.leases.insert(lease, now + LEASE_TTL_MS);
            if d.breaker != BreakerState::Closed && d.open_until <= now {
                d.breaker = BreakerState::HalfOpen;
                d.probes += 1;
            }
        });
        ready(())
    }

    fn release<'a>(&'a self, id: &'a str, lease: u64) -> BackendFuture<'a, ()> {
        self.with(id, None, |d| d.leases.remove(&lease));
        ready(())
    }

    fn record_success<'a>(&'a self, id: &'a str, latency_ms: f64, ttft: bool, now: u64) -> BackendFuture<'a, ()> {
        self.with(id, Some(now), |d| {
            if ttft {
                d.ttft = Some(ewma(d.ttft, latency_ms));
            } else {
                d.latency = Some(ewma(d.latency, latency_ms));
            }
            if d.breaker == BreakerState::HalfOpen {
                d.breaker = BreakerState::Closed;
                d.probes = d.probes.saturating_sub(1);
                d.cooldown_ms = 0;
                d.failures.clear();
            }
        });
        ready(())
    }

    fn record_failure<'a>(&'a self, id: &'a str, p: FailurePolicy, now: u64) -> BackendFuture<'a, ()> {
        self.with(id, Some(now), |d| {
            d.failures.push_back(now);
            if p.group_size <= 1 || p.cooldown.is_zero() {
                return;
            }
            let base = p.cooldown.max(p.retry_after.unwrap_or_default()).as_millis() as u64;
            if d.breaker == BreakerState::HalfOpen {
                // A failed probe reopens the breaker with a longer cooldown.
                d.probes = d.probes.saturating_sub(1);
                let next = (d.cooldown_ms.max(base) * 2).min(p.max_cooldown.as_millis() as u64).max(base);
                d.open(now, next);
            } else if d.breaker == BreakerState::Closed && (p.immediate || d.failures.len() as u32 > p.allowed_fails) {
                d.open(now, base);
            }
        });
        ready(())
    }

    fn record_neutral<'a>(&'a self, id: &'a str) -> BackendFuture<'a, ()> {
        self.with(id, None, |d| {
            if d.breaker == BreakerState::HalfOpen {
                d.probes = d.probes.saturating_sub(1);
            }
        });
        ready(())
    }

    fn record_usage<'a>(&'a self, id: &'a str, requests: u64, tokens: u64, now: u64) -> BackendFuture<'a, ()> {
        self.with(id, Some(now), |d| {
            d.minute_requests += requests;
            d.minute_tokens += tokens;
        });
        ready(())
    }

    fn next_round_robin<'a>(&'a self, group: &'a str) -> BackendFuture<'a, u64> {
        let n = self.rr.lock().unwrap().entry(group.to_string()).or_default().fetch_add(1, Ordering::Relaxed);
        ready(n)
    }

    fn set_health<'a>(&'a self, id: &'a str, health: HealthStatus) -> BackendFuture<'a, ()> {
        self.with(id, None, |d| d.health = Some(health));
        ready(())
    }
}

/// Behavioural contract every backend must satisfy; run against each implementation.
#[cfg(test)]
pub(crate) mod contract {
    use super::*;

    fn policy(immediate: bool) -> FailurePolicy {
        FailurePolicy {
            immediate,
            allowed_fails: 2,
            cooldown: Duration::from_millis(1000),
            max_cooldown: Duration::from_millis(5000),
            retry_after: None,
            group_size: 2,
        }
    }

    async fn snap(b: &dyn StateBackend, id: &str, now: u64) -> DeploymentSnapshot {
        b.snapshot(&[id.to_string()], now).await.unwrap().remove(0)
    }

    pub async fn run(b: &dyn StateBackend, prefix: &str) {
        let id = |s: &str| format!("{prefix}{s}");
        let t0 = 10_000_000;

        // Leases count as in-flight until released.
        let a = id("lease");
        b.acquire(&a, 1, t0).await.unwrap();
        b.acquire(&a, 2, t0).await.unwrap();
        assert_eq!(snap(b, &a, t0).await.in_flight, 2);
        b.release(&a, 1).await.unwrap();
        assert_eq!(snap(b, &a, t0).await.in_flight, 1);

        // Latency and TTFT are tracked separately as EWMAs.
        let l = id("lat");
        b.record_success(&l, 100.0, false, t0).await.unwrap();
        b.record_success(&l, 200.0, false, t0).await.unwrap();
        b.record_success(&l, 50.0, true, t0).await.unwrap();
        let s = snap(b, &l, t0).await;
        assert!((s.latency_ms.unwrap() - 130.0).abs() < 1e-6);
        assert_eq!(s.ttft_ms, Some(50.0));

        // allowed_fails then open; cooldown, half-open probe, failed probe doubles cooldown,
        // successful probe closes.
        let c = id("breaker");
        for _ in 0..2 {
            b.record_failure(&c, policy(false), t0).await.unwrap();
        }
        assert_eq!(snap(b, &c, t0).await.breaker, BreakerState::Closed);
        b.record_failure(&c, policy(false), t0).await.unwrap();
        let s = snap(b, &c, t0).await;
        assert_eq!((s.breaker, s.open_until_ms), (BreakerState::Open, t0 + 1000));
        assert!(!s.admits(t0 + 999, 1));
        assert!(s.admits(t0 + 1000, 1));
        b.acquire(&c, 10, t0 + 1000).await.unwrap();
        let s = snap(b, &c, t0 + 1000).await;
        assert_eq!((s.breaker, s.probes_in_flight), (BreakerState::HalfOpen, 1));
        assert!(!s.admits(t0 + 1000, 1), "only one probe at a time");
        b.record_failure(&c, policy(false), t0 + 1000).await.unwrap();
        b.release(&c, 10).await.unwrap();
        let s = snap(b, &c, t0 + 1000).await;
        assert_eq!((s.breaker, s.open_until_ms, s.probes_in_flight), (BreakerState::Open, t0 + 3000, 0));
        b.acquire(&c, 11, t0 + 3000).await.unwrap();
        b.record_success(&c, 10.0, false, t0 + 3000).await.unwrap();
        b.release(&c, 11).await.unwrap();
        let s = snap(b, &c, t0 + 3000).await;
        assert_eq!((s.breaker, s.recent_failures), (BreakerState::Closed, 0));

        // Immediate errors open at once; a lone deployment never opens.
        let i = id("immediate");
        b.record_failure(&i, policy(true), t0).await.unwrap();
        assert_eq!(snap(b, &i, t0).await.breaker, BreakerState::Open);
        let solo = id("solo");
        b.record_failure(&solo, FailurePolicy { group_size: 1, ..policy(true) }, t0).await.unwrap();
        assert_eq!(snap(b, &solo, t0).await.breaker, BreakerState::Closed);

        // Retry-After lengthens the cooldown.
        let ra = id("retry_after");
        b.record_failure(&ra, FailurePolicy { retry_after: Some(Duration::from_millis(4000)), ..policy(true) }, t0)
            .await
            .unwrap();
        assert_eq!(snap(b, &ra, t0).await.open_until_ms, t0 + 4000);

        // A neutral outcome frees the probe slot without closing.
        let n = id("neutral");
        b.record_failure(&n, policy(true), t0).await.unwrap();
        b.acquire(&n, 20, t0 + 1000).await.unwrap();
        b.record_neutral(&n).await.unwrap();
        let s = snap(b, &n, t0 + 1000).await;
        assert_eq!((s.breaker, s.probes_in_flight), (BreakerState::HalfOpen, 0));

        // Per-minute usage resets with the minute.
        let u = id("usage");
        b.record_usage(&u, 1, 100, t0).await.unwrap();
        b.record_usage(&u, 1, 50, t0).await.unwrap();
        let s = snap(b, &u, t0).await;
        assert_eq!((s.minute_requests, s.minute_tokens), (2, 150));
        assert_eq!(snap(b, &u, t0 + 60_000).await.minute_tokens, 0);

        // Round-robin cursor and health are shared.
        let g = id("group");
        let first = b.next_round_robin(&g).await.unwrap();
        assert_eq!(b.next_round_robin(&g).await.unwrap(), first + 1);
        let h = id("health");
        b.set_health(
            &h,
            HealthStatus { healthy: false, checked_at_ms: t0, latency_ms: None, error: Some("down".into()) },
        )
        .await
        .unwrap();
        assert!(!snap(b, &h, t0).await.health.unwrap().healthy);
    }

    #[tokio::test]
    async fn memory_backend_satisfies_contract() {
        run(&MemoryBackend::default(), "").await;
    }
}
