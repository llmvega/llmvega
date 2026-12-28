//! The webhook guardrail: a check request POSTed as JSON, a verdict back. Built for speed: one
//! client per guardrail keeps its connections open; each call has a time limit; a guardrail that
//! keeps failing is skipped until its breaker lets it be tried again; and an answer is reused for
//! the same text for `cache_ttl`.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

use hmac::{Hmac, Mac};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use sha2::{Digest, Sha256};

use crate::{CheckRequest, Verdict};

pub const SIGNATURE_HEADER: &str = "x-llmvega-signature";

/// How a guardrail is reached and how long it is waited for.
#[derive(Debug, Clone)]
pub struct WebhookSettings {
    pub name: String,
    pub url: String,
    /// Sent with every check, such as a credential.
    pub headers: BTreeMap<String, String>,
    /// Signs each check: `x-llmvega-signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of "t.body">`.
    pub signing_secret: Option<String>,
    pub timeout: Duration,
    /// How long an answer is reused for the same text; zero reuses none.
    pub cache_ttl: Duration,
    /// Failures (errors or timeouts) within `breaker_window` that make it be skipped.
    pub breaker_failures: u32,
    pub breaker_window: Duration,
    /// How long it is skipped before it is tried again.
    pub breaker_cooldown: Duration,
}

/// Why a check gave no verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckFailure {
    /// No answer within the time limit.
    Timeout,
    /// Skipped: it has been failing, and its breaker is open.
    Skipped,
    /// It answered, but not with a verdict, or could not be reached.
    Failed(String),
}

impl CheckFailure {
    pub fn describe(&self) -> String {
        match self {
            CheckFailure::Timeout => "no answer within its time limit".into(),
            CheckFailure::Skipped => "skipped while it keeps failing".into(),
            CheckFailure::Failed(why) => why.clone(),
        }
    }
}

/// Stops calling a guardrail that keeps failing, so that every request does not wait out its time
/// limit; after a cooldown one call is let through to see whether it is back.
#[derive(Debug)]
pub struct Breaker {
    failures: u32,
    window: Duration,
    cooldown: Duration,
    state: Mutex<(VecDeque<Instant>, Option<Instant>)>,
}

impl Breaker {
    pub fn new(failures: u32, window: Duration, cooldown: Duration) -> Self {
        Self { failures: failures.max(1), window, cooldown, state: Mutex::new((VecDeque::new(), None)) }
    }

    /// Whether a call may be made now. Once the cooldown is over, one call is let through and the
    /// breaker stays open for another cooldown unless it succeeds.
    pub fn allow(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        match state.1 {
            Some(until) if Instant::now() < until => false,
            Some(_) => {
                state.1 = Some(Instant::now() + self.cooldown);
                true
            }
            None => true,
        }
    }

    pub fn succeeded(&self) {
        let mut state = self.state.lock().unwrap();
        state.0.clear();
        state.1 = None;
    }

    pub fn failed(&self) {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap();
        if state.1.is_some() {
            // A trial call failed: wait a full cooldown again.
            state.1 = Some(now + self.cooldown);
            return;
        }
        state.0.push_back(now);
        while state.0.front().is_some_and(|t| now.duration_since(*t) > self.window) {
            state.0.pop_front();
        }
        if state.0.len() as u32 >= self.failures {
            state.0.clear();
            state.1 = Some(now + self.cooldown);
        }
    }

    pub fn is_open(&self) -> bool {
        self.state.lock().unwrap().1.is_some_and(|until| Instant::now() < until)
    }
}

/// Recent verdicts by a hash of what was checked. Holds no text.
#[derive(Debug, Default)]
pub struct VerdictCache {
    entries: Mutex<HashMap<[u8; 32], (Instant, Verdict)>>,
}

const MOST_CACHED: usize = 10_000;

impl VerdictCache {
    pub fn key(request: &CheckRequest) -> [u8; 32] {
        let mut hasher = Sha256::new();
        // Everything but the request's own id, which differs every time.
        let mut context = request.context.clone();
        context.request_id.clear();
        let what = serde_json::json!([request.phase, request.streaming, request.texts, request.tools, context]);
        hasher.update(what.to_string().as_bytes());
        hasher.finalize().into()
    }

    pub fn get(&self, key: &[u8; 32]) -> Option<Verdict> {
        let entries = self.entries.lock().unwrap();
        entries.get(key).filter(|(until, _)| Instant::now() < *until).map(|(_, v)| v.clone())
    }

    pub fn put(&self, key: [u8; 32], verdict: Verdict, ttl: Duration) {
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap();
        if entries.len() >= MOST_CACHED {
            entries.retain(|_, (until, _)| now < *until);
            if entries.len() >= MOST_CACHED {
                entries.clear();
            }
        }
        entries.insert(key, (now + ttl, verdict));
    }
}

/// The signature header's value for `body` sent at `timestamp`.
pub fn signature(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC takes a key of any length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    format!("t={timestamp},v1={}", hex::encode(mac.finalize().into_bytes()))
}

pub struct WebhookGuardrail {
    settings: WebhookSettings,
    url: reqwest::Url,
    http: reqwest::Client,
    headers: HeaderMap,
    breaker: Breaker,
    cache: VerdictCache,
}

impl WebhookGuardrail {
    pub fn new(settings: WebhookSettings) -> Result<Self, String> {
        let url = reqwest::Url::parse(&settings.url).map_err(|_| format!("{}: the URL is not valid", settings.name))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!("{}: the URL must be http(s)", settings.name));
        }
        let mut headers = HeaderMap::new();
        for (name, value) in &settings.headers {
            let header = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| format!("{}: `{name}` is not a header name", settings.name))?;
            let mut value = HeaderValue::from_str(value)
                .map_err(|_| format!("{}: the value of `{name}` is not valid", settings.name))?;
            value.set_sensitive(true);
            headers.insert(header, value);
        }
        let http = reqwest::Client::builder()
            // A redirect could take the text somewhere it was not meant to go.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(settings.timeout)
            .connect_timeout(settings.timeout)
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(64)
            .tcp_nodelay(true)
            .build()
            .map_err(|e| e.to_string())?;
        let breaker = Breaker::new(settings.breaker_failures, settings.breaker_window, settings.breaker_cooldown);
        Ok(Self { url, http, headers, breaker, cache: VerdictCache::default(), settings })
    }

    pub fn name(&self) -> &str {
        &self.settings.name
    }

    pub fn breaker(&self) -> &Breaker {
        &self.breaker
    }

    /// The verdict for `request`, and whether it was a reused one.
    pub async fn check(&self, request: &CheckRequest) -> Result<(Verdict, bool), CheckFailure> {
        let caching = !self.settings.cache_ttl.is_zero();
        let key = caching.then(|| VerdictCache::key(request));
        if let Some(key) = &key
            && let Some(verdict) = self.cache.get(key)
        {
            return Ok((verdict, true));
        }
        if !self.breaker.allow() {
            return Err(CheckFailure::Skipped);
        }
        let outcome = tokio::time::timeout(self.settings.timeout, self.call(request)).await;
        let verdict = match outcome {
            Ok(Ok(verdict)) => verdict,
            Ok(Err(why)) => {
                self.breaker.failed();
                return Err(CheckFailure::Failed(why));
            }
            Err(_) => {
                self.breaker.failed();
                return Err(CheckFailure::Timeout);
            }
        };
        self.breaker.succeeded();
        if let Some(key) = key {
            self.cache.put(key, verdict.clone(), self.settings.cache_ttl);
        }
        Ok((verdict, false))
    }

    async fn call(&self, request: &CheckRequest) -> Result<Verdict, String> {
        let body = serde_json::to_vec(request).map_err(|_| "the check could not be written as JSON".to_string())?;
        let mut call = self
            .http
            .post(self.url.clone())
            .headers(self.headers.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        if let Some(secret) = &self.settings.signing_secret {
            call = call.header(SIGNATURE_HEADER, signature(secret.as_bytes(), chrono::Utc::now().timestamp(), &body));
        }
        let response = call.body(body).send().await.map_err(|e| {
            // Without the URL, which can hold a credential.
            if e.is_timeout() {
                "no answer within its time limit".to_string()
            } else {
                "it could not be reached".to_string()
            }
        })?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("it answered {status}"));
        }
        let bytes = response.bytes().await.map_err(|_| "its answer could not be read".to_string())?;
        let verdict: Verdict = serde_json::from_slice(&bytes).map_err(|_| "its answer is not a verdict".to_string())?;
        if let Verdict::Mask { texts } = &verdict
            && texts.len() != request.texts.len()
        {
            return Err(format!("it masked {} texts of the {} sent", texts.len(), request.texts.len()));
        }
        Ok(verdict)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CheckContext, Phase, Text};

    fn request(text: &str, request_id: &str) -> CheckRequest {
        CheckRequest {
            schema: crate::SCHEMA.into(),
            phase: Phase::PreCall,
            streaming: false,
            texts: vec![Text { role: "user".into(), text: text.into() }],
            tools: vec![],
            context: CheckContext { request_id: request_id.into(), call_type: "chat".into(), ..Default::default() },
        }
    }

    #[test]
    fn the_breaker_opens_after_failures_and_tries_again_after_its_cooldown() {
        let breaker = Breaker::new(3, Duration::from_secs(10), Duration::from_millis(50));
        for _ in 0..2 {
            breaker.failed();
        }
        assert!(breaker.allow(), "two failures are fewer than three");
        breaker.failed();
        assert!(!breaker.allow() && breaker.is_open());
        std::thread::sleep(Duration::from_millis(60));
        assert!(breaker.allow(), "one trial after the cooldown");
        assert!(!breaker.allow(), "and only one");
        breaker.failed();
        assert!(!breaker.allow(), "a failed trial waits a full cooldown again");
        std::thread::sleep(Duration::from_millis(60));
        assert!(breaker.allow());
        breaker.succeeded();
        assert!(breaker.allow() && !breaker.is_open());
    }

    #[test]
    fn the_same_text_has_the_same_key_whatever_the_request() {
        assert_eq!(VerdictCache::key(&request("hi", "a")), VerdictCache::key(&request("hi", "b")));
        assert_ne!(VerdictCache::key(&request("hi", "a")), VerdictCache::key(&request("hey", "a")));
        let mut other_team = request("hi", "a");
        other_team.context.team_id = Some("t2".into());
        assert_ne!(VerdictCache::key(&request("hi", "a")), VerdictCache::key(&other_team));
        let cache = VerdictCache::default();
        let key = VerdictCache::key(&request("hi", "a"));
        cache.put(key, Verdict::Allow, Duration::from_millis(30));
        assert_eq!(cache.get(&key), Some(Verdict::Allow));
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(cache.get(&key), None, "expired");
    }

    #[test]
    fn verdicts_read_as_documented() {
        let parse = |s: &str| serde_json::from_str::<Verdict>(s).unwrap();
        assert_eq!(parse(r#"{"action":"allow"}"#), Verdict::Allow);
        assert_eq!(parse(r#"{"action":"block","reason":"pii"}"#), Verdict::Block { reason: Some("pii".into()) });
        assert_eq!(
            parse(r#"{"action":"mask","texts":[null,"x"]}"#),
            Verdict::Mask { texts: vec![None, Some("x".into())] }
        );
        assert!(serde_json::from_str::<Verdict>(r#"{"action":"maybe"}"#).is_err());
    }

    #[test]
    fn the_signature_covers_the_time_and_the_body() {
        let one = signature(b"0123456789abcdef", 1_700_000_000, b"{}");
        assert!(one.starts_with("t=1700000000,v1="));
        assert_ne!(one, signature(b"0123456789abcdef", 1_700_000_001, b"{}"));
        assert_ne!(one, signature(b"0123456789abcdef", 1_700_000_000, b"{ }"));
    }
}
