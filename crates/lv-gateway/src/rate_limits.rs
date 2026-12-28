//! Rate limits (ARCHITECTURE.md §9.3): requests and tokens per minute, tokens per day, requests per
//! session, and parallel requests, on every level at once.
//!
//! One atomic step checks everything that applies to a request and, only if all of it passes, counts
//! it, in one round trip. Windows are two fixed windows weighed together, which approximates a sliding
//! one in a single small counter. Tokens are estimated on the way in and corrected on the way out.
//! Parallel slots are leases that expire, so a crashed instance cannot leak them. All keys share one
//! hash slot so the step works on Redis Cluster, at the cost of that slot's node carrying this traffic.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use lv_config::{RateLimitsConfig, RedisDownPolicy};
use lv_store::{RateLimit, Store, budget_applies};
use lv_types::{ErrorKind, LvError};
use redis::{Script, aio::ConnectionManager};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{AppState, AuthContext};

const REDIS_TIMEOUT: Duration = Duration::from_millis(250);
const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;
const SESSION_MS: i64 = 86_400_000;
const CACHE_CAPACITY: usize = 100_000;
const ACTIVE_WINDOW_MS: i64 = 60_000;
const CHARS_PER_TOKEN: usize = 4;

/// All or nothing: nothing is counted unless every limit passes.
const CHECK_SCRIPT: &str = r#"
local now = tonumber(ARGV[1])
local items = cjson.decode(ARGV[2])
local values = {}
for i, item in ipairs(items) do
  if item.lease_ms then
    redis.call('ZREMRANGEBYSCORE', item.key, '-inf', now)
    local held = redis.call('ZCARD', item.key)
    values[i] = held
    if item.hard and held + 1 > item.limit then
      return cjson.encode({blocked = i - 1, values = values})
    end
  else
    local start = now - (now % item.window)
    local current = tonumber(redis.call('GET', item.key .. ':' .. start) or '0')
    local previous = tonumber(redis.call('GET', item.key .. ':' .. (start - item.window)) or '0')
    local used = math.ceil(previous * (1 - (now - start) / item.window)) + current
    values[i] = used
    if item.hard and used > 0 and used + item.cost > item.limit then
      return cjson.encode({blocked = i - 1, values = values})
    end
    if item.hard and item.exact and item.cost > item.limit then
      return cjson.encode({blocked = i - 1, values = values})
    end
  end
end
for _, item in ipairs(items) do
  if item.lease_ms then
    redis.call('ZADD', item.key, now + item.lease_ms, item.lease)
    redis.call('PEXPIRE', item.key, item.lease_ms * 2)
  else
    local start = now - (now % item.window)
    local key = item.key .. ':' .. start
    redis.call('INCRBY', key, item.cost)
    redis.call('PEXPIRE', key, item.window * 2)
  end
end
return cjson.encode({blocked = -1, values = values})
"#;

/// Reads what the step would see, and changes nothing: for showing how much of a limit is in use.
const PEEK_SCRIPT: &str = r#"
local now = tonumber(ARGV[1])
local items = cjson.decode(ARGV[2])
local values = {}
for i, item in ipairs(items) do
  if item.lease_ms then
    values[i] = redis.call('ZCOUNT', item.key, '(' .. now, '+inf')
  else
    local start = now - (now % item.window)
    local current = tonumber(redis.call('GET', item.key .. ':' .. start) or '0')
    local previous = tonumber(redis.call('GET', item.key .. ':' .. (start - item.window)) or '0')
    values[i] = math.ceil(previous * (1 - (now - start) / item.window)) + current
  end
end
return cjson.encode({blocked = -1, values = values})
"#;

/// How much of one limit is in use now.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct LimitUsage {
    pub rpm: Option<Measure>,
    pub tpm: Option<Measure>,
    pub tpd: Option<Measure>,
    pub max_parallel: Option<Measure>,
    /// Requests the session asked about has made, when the limit caps requests per session.
    pub session: Option<Measure>,
    /// `shared` when every instance counts in Redis; `this_instance` when only this process's
    /// counts are known (no Redis, or Redis unreachable and limits held per instance).
    pub counted: &'static str,
}

#[derive(Debug, Clone, Copy, Serialize, schemars::JsonSchema)]
pub struct Measure {
    pub used: i64,
    pub limit: i64,
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// One limit, as the atomic step sees it.
#[derive(Debug, Clone, Serialize)]
struct Item {
    key: String,
    limit: i64,
    /// Refuses at the limit. A soft limit is only counted, and judged afterwards.
    hard: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    window: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost: Option<i64>,
    /// Refuses even an empty window if the request alone exceeds the limit.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    exact: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    lease_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lease: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Checked {
    blocked: i64,
    #[serde(default, deserialize_with = "values_or_empty")]
    values: Vec<i64>,
}

/// cjson writes an empty table as an object, and fractions as numbers.
fn values_or_empty<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<i64>, D::Error> {
    let raw = Value::deserialize(d)?;
    Ok(raw.as_array().map(|a| a.iter().map(|v| v.as_f64().unwrap_or(0.0).ceil() as i64).collect()).unwrap_or_default())
}

/// What is held for a request until it finishes.
#[derive(Debug, Clone, Default)]
pub struct LimitHold {
    /// Token counters and what was reserved on them, to correct to what was used.
    tokens: Vec<(String, i64)>,
    leases: Vec<(String, String)>,
    /// Which backend counted it, so that it is corrected in the same place.
    local: bool,
}

/// The tightest limits on a request, for its response headers.
#[derive(Debug, Clone, Copy, Default)]
pub struct LimitView {
    pub limit_requests: Option<i64>,
    pub remaining_requests: Option<i64>,
    pub limit_tokens: Option<i64>,
    pub remaining_tokens: Option<i64>,
}

#[derive(Default)]
struct LocalCounters {
    windows: HashMap<String, (i64, i64)>,
    leases: HashMap<String, HashMap<String, i64>>,
    active: HashMap<String, HashMap<String, i64>>,
}

impl LocalCounters {
    fn sweep(&mut self, now: i64) {
        if self.windows.len() > CACHE_CAPACITY {
            self.windows.retain(|_, (_, expires)| *expires > now);
        }
    }

    /// The same reading as the peek script: what is in use, changing nothing.
    fn peek(&self, now: i64, items: &[Item]) -> Vec<i64> {
        items
            .iter()
            .map(|item| {
                if item.lease_ms.is_some() {
                    self.leases.get(&item.key).map_or(0, |held| held.values().filter(|e| **e > now).count() as i64)
                } else {
                    let window = item.window.unwrap_or(MINUTE_MS);
                    let start = now - now.rem_euclid(window);
                    let read = |key: String| self.windows.get(&key).map_or(0, |(value, _)| *value);
                    let current = read(format!("{}:{start}", item.key));
                    let previous = read(format!("{}:{}", item.key, start - window));
                    let share = 1.0 - (now - start) as f64 / window as f64;
                    (previous as f64 * share).ceil() as i64 + current
                }
            })
            .collect()
    }

    /// The same step as the script, for running without Redis.
    fn check(&mut self, now: i64, items: &[Item]) -> Checked {
        self.sweep(now);
        let mut values = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            if let Some(_lease) = item.lease_ms {
                let held = self.leases.entry(item.key.clone()).or_default();
                held.retain(|_, expires| *expires > now);
                let count = held.len() as i64;
                values.push(count);
                if item.hard && count + 1 > item.limit {
                    return Checked { blocked: i as i64, values };
                }
            } else {
                let window = item.window.unwrap_or(MINUTE_MS);
                let start = now - now.rem_euclid(window);
                let read = |key: String| self.windows.get(&key).map_or(0, |(value, _)| *value);
                let current = read(format!("{}:{start}", item.key));
                let previous = read(format!("{}:{}", item.key, start - window));
                let share = 1.0 - (now - start) as f64 / window as f64;
                let used = (previous as f64 * share).ceil() as i64 + current;
                values.push(used);
                let cost = item.cost.unwrap_or(0);
                if item.hard && ((used > 0 && used + cost > item.limit) || (item.exact && cost > item.limit)) {
                    return Checked { blocked: i as i64, values };
                }
            }
        }
        for item in items {
            if let (Some(lease_ms), Some(lease)) = (item.lease_ms, &item.lease) {
                self.leases.entry(item.key.clone()).or_default().insert(lease.clone(), now + lease_ms);
            } else {
                let window = item.window.unwrap_or(MINUTE_MS);
                let start = now - now.rem_euclid(window);
                let entry = self.windows.entry(format!("{}:{start}", item.key)).or_insert((0, now + window * 2));
                entry.0 += item.cost.unwrap_or(0);
            }
        }
        Checked { blocked: -1, values }
    }
}

type CachedLimits = (Arc<Vec<Arc<RateLimit>>>, Instant);

pub struct LimitEngine {
    redis: Option<ConnectionManager>,
    prefix: String,
    local: Mutex<LocalCounters>,
    cache: Mutex<HashMap<(String, String), CachedLimits>>,
    cache_ttl: Duration,
    check_script: Script,
    peek_script: Script,
    breaker: lv_router::RedisBreaker,
    config: RateLimitsConfig,
}

fn tokens_reserved(raw: Option<&Value>, fraction: f64) -> i64 {
    let Some(raw) = raw else {
        return 0;
    };
    let prompt = raw.to_string().len() / CHARS_PER_TOKEN;
    let output = ["max_tokens", "max_completion_tokens", "max_output_tokens"]
        .iter()
        .find_map(|field| raw.get(*field).and_then(Value::as_u64))
        .unwrap_or(0);
    prompt as i64 + (output as f64 * fraction).ceil() as i64
}

/// A subject's share of what a model group can do, by weight among those active.
pub(crate) fn dynamic_share(capacity: u64, weight: i64, total_weight: i64) -> f64 {
    if total_weight <= 0 {
        return capacity as f64;
    }
    capacity as f64 * weight as f64 / total_weight as f64
}

impl LimitEngine {
    pub(crate) fn new(
        config: &RateLimitsConfig,
        redis: Option<ConnectionManager>,
        namespace: &str,
        cache_ttl: Duration,
    ) -> Self {
        if redis.is_none() {
            tracing::warn!("no Redis configured: rate limits are counted per instance, so run only one instance");
        }
        Self {
            redis,
            // A hash tag: every key lands in one slot, so one script can touch them all.
            prefix: format!("{{{namespace}:rl}}"),
            local: Mutex::default(),
            cache: Mutex::default(),
            cache_ttl,
            check_script: Script::new(CHECK_SCRIPT),
            peek_script: Script::new(PEEK_SCRIPT),
            breaker: lv_router::RedisBreaker::default(),
            config: config.clone(),
        }
    }

    pub(crate) fn clear(&self) {
        self.cache.lock().unwrap().clear();
    }

    /// How much of `limit` is in use now, read where the gateway counts it, without counting.
    /// Requests per session are counted per session, so they are read only for `session`.
    pub(crate) async fn usage(&self, limit: &RateLimit, session: Option<&str>) -> Result<LimitUsage, LvError> {
        let key = |field: &str| format!("{}:{}:{field}", self.prefix, limit.id);
        let window = |field: &str, width: i64| Item {
            key: key(field),
            limit: 0,
            hard: false,
            window: Some(width),
            cost: Some(0),
            exact: false,
            lease_ms: None,
            lease: None,
        };
        let mut wanted: Vec<(&str, i64, Item)> = vec![];
        if let Some(v) = limit.rpm {
            wanted.push(("rpm", v, window("rpm", MINUTE_MS)));
        }
        if let Some(v) = limit.tpm {
            wanted.push(("tpm", v, window("tpm", MINUTE_MS)));
        }
        if let Some(v) = limit.tpd {
            wanted.push(("tpd", v, window("tpd", DAY_MS)));
        }
        if let Some(v) = limit.max_parallel {
            let lease = Item { lease_ms: Some(1), window: None, cost: None, ..window("parallel", 0) };
            wanted.push(("max_parallel", i64::from(v), lease));
        }
        if let (Some(most), Some(session)) = (limit.max_session_requests, session) {
            let item = Item { key: format!("{}:s:{session}", key("session")), ..window("", SESSION_MS) };
            wanted.push(("session", most, item));
        }
        let items: Vec<Item> = wanted.iter().map(|(_, _, item)| item.clone()).collect();
        let now = now_ms();
        let (values, counted) = match &self.redis {
            Some(redis) if !items.is_empty() => {
                let mut connection = redis.clone();
                let mut call = self.peek_script.prepare_invoke();
                call.arg(now).arg(serde_json::to_string(&items).unwrap_or_default());
                let unavailable = || LvError::new(ErrorKind::ServiceUnavailable, "cannot read rate limit counters now");
                match tokio::time::timeout(REDIS_TIMEOUT, call.invoke_async::<String>(&mut connection)).await {
                    Ok(Ok(reply)) => {
                        let checked: Checked = serde_json::from_str(&reply).map_err(|_| unavailable())?;
                        (checked.values, "shared")
                    }
                    // Requests may be counted here meanwhile, if the policy holds limits per instance.
                    _ if self.config.on_redis_down == RedisDownPolicy::Local => {
                        (self.local.lock().unwrap().peek(now, &items), "this_instance")
                    }
                    _ => return Err(unavailable()),
                }
            }
            Some(_) => (vec![], "shared"),
            None => (self.local.lock().unwrap().peek(now, &items), "this_instance"),
        };
        let mut out = LimitUsage { rpm: None, tpm: None, tpd: None, max_parallel: None, session: None, counted };
        for (i, (name, limit, _)) in wanted.iter().enumerate() {
            let measure = Some(Measure { used: values.get(i).copied().unwrap_or(0), limit: *limit });
            match *name {
                "rpm" => out.rpm = measure,
                "tpm" => out.tpm = measure,
                "tpd" => out.tpd = measure,
                "session" => out.session = measure,
                _ => out.max_parallel = measure,
            }
        }
        Ok(out)
    }

    /// Whether the counters every instance shares answer now; `None` when each instance counts
    /// on its own.
    pub(crate) async fn shared_counters(&self) -> Option<Result<(), String>> {
        let mut connection = self.redis.as_ref()?.clone();
        let ping = redis::cmd("PING");
        Some(match tokio::time::timeout(REDIS_TIMEOUT, ping.query_async::<String>(&mut connection)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "cannot reach the rate limit counters");
                Err("cannot reach the counters".into())
            }
            Err(_) => Err("the counters did not answer in time".into()),
        })
    }

    async fn limits_of(&self, store: &Store, entities: &[(String, String)]) -> Result<Vec<Arc<RateLimit>>, LvError> {
        let mut found = vec![];
        let mut missing = vec![];
        {
            let cache = self.cache.lock().unwrap();
            for entity in entities {
                match cache.get(entity).filter(|(_, at)| at.elapsed() < self.cache_ttl) {
                    Some((limits, _)) => found.extend(limits.iter().cloned()),
                    None => missing.push(entity.clone()),
                }
            }
        }
        if missing.is_empty() {
            return Ok(found);
        }
        let rows = store.active_rate_limits(&missing).await.map_err(|e| {
            tracing::error!(error = %e, "cannot read rate limits");
            LvError::new(ErrorKind::ServiceUnavailable, "rate limit checks are temporarily unavailable")
        })?;
        let mut grouped: HashMap<(String, String), Vec<Arc<RateLimit>>> =
            missing.iter().map(|e| (e.clone(), vec![])).collect();
        for row in rows {
            let row = Arc::new(row);
            found.push(row.clone());
            grouped.entry((row.entity_type.clone(), row.entity_id.clone())).or_default().push(row);
        }
        let mut cache = self.cache.lock().unwrap();
        if cache.len() > CACHE_CAPACITY {
            cache.clear();
        }
        let now = Instant::now();
        for (entity, limits) in grouped {
            cache.insert(entity, (Arc::new(limits), now));
        }
        Ok(found)
    }

    /// Runs the step, in Redis or here. Without Redis at all, this process is the only counter. If
    /// Redis fails, the configured policy decides, and each instance holds its share of the limit.
    async fn run(&self, now: i64, items: &[Item]) -> Result<(Checked, bool, f64), LvError> {
        if let Some(redis) = &self.redis {
            if !self.breaker.is_open() {
                let mut connection = redis.clone();
                let body = serde_json::to_string(items).unwrap_or_default();
                let mut call = self.check_script.prepare_invoke();
                call.arg(now).arg(body);
                match tokio::time::timeout(REDIS_TIMEOUT, call.invoke_async::<String>(&mut connection)).await {
                    Ok(Ok(reply)) => match serde_json::from_str(&reply) {
                        Ok(checked) => return Ok((checked, false, 1.0)),
                        Err(e) => tracing::warn!(error = %e, "cannot read a rate limit answer"),
                    },
                    Ok(Err(e)) => {
                        self.breaker.note(&e);
                        tracing::warn!(error = %e, "cannot reach Redis for rate limits");
                    }
                    Err(_) => {
                        self.breaker.trip();
                        tracing::warn!("timed out reaching Redis for rate limits");
                    }
                }
            }
            match self.config.on_redis_down {
                RedisDownPolicy::Open => return Ok((Checked { blocked: -1, values: vec![] }, true, 1.0)),
                RedisDownPolicy::Closed => {
                    return Err(LvError::new(
                        ErrorKind::ServiceUnavailable,
                        "rate limit checks are temporarily unavailable",
                    ));
                }
                RedisDownPolicy::Local => {}
            }
            let share = 1.0 / self.config.expected_instances.max(1) as f64;
            let scaled: Vec<Item> = items
                .iter()
                .map(|item| Item { limit: ((item.limit as f64 * share).ceil() as i64).max(1), ..item.clone() })
                .collect();
            return Ok((self.local.lock().unwrap().check(now, &scaled), true, share));
        }
        Ok((self.local.lock().unwrap().check(now, items), true, 1.0))
    }

    async fn finish(&self, hold: LimitHold, tokens_used: u64, window_start: impl Fn(&str) -> i64) {
        if hold.tokens.is_empty() && hold.leases.is_empty() {
            return;
        }
        let used = i64::try_from(tokens_used).unwrap_or(i64::MAX);
        if hold.local {
            let mut local = self.local.lock().unwrap();
            for (key, reserved) in &hold.tokens {
                if let Some(entry) = local.windows.get_mut(&format!("{key}:{}", window_start(key))) {
                    entry.0 += used - reserved;
                }
            }
            for (key, lease) in &hold.leases {
                if let Some(held) = local.leases.get_mut(key) {
                    held.remove(lease);
                }
            }
            return;
        }
        let Some(redis) = self.redis.as_ref().filter(|_| !self.breaker.is_open()) else {
            return;
        };
        let mut connection = redis.clone();
        let mut pipe = redis::pipe();
        for (key, reserved) in &hold.tokens {
            pipe.cmd("INCRBY").arg(format!("{key}:{}", window_start(key))).arg(used - reserved).ignore();
        }
        for (key, lease) in &hold.leases {
            pipe.cmd("ZREM").arg(key).arg(lease).ignore();
        }
        // If this fails, tokens stay as estimated and leases run out by themselves.
        if let Ok(Err(e)) = tokio::time::timeout(REDIS_TIMEOUT, pipe.query_async::<()>(&mut connection)).await {
            tracing::warn!(error = %e, "cannot settle rate limit counters");
        }
    }

    /// Who has been asking for a group lately, and their total weight.
    async fn active_weight(&self, group: &str, subject: &str, weight: i64, now: i64) -> i64 {
        let member = format!("{subject}|{weight}");
        let key = format!("{}:active:{group}", self.prefix);
        let sum = |members: &[String]| -> i64 {
            members.iter().filter_map(|m| m.rsplit('|').next()?.parse::<i64>().ok()).sum()
        };
        if let Some(redis) = self.redis.as_ref().filter(|_| !self.breaker.is_open()) {
            let mut connection = redis.clone();
            let mut pipe = redis::pipe();
            pipe.cmd("ZADD")
                .arg(&key)
                .arg(now)
                .arg(&member)
                .ignore()
                .cmd("ZREMRANGEBYSCORE")
                .arg(&key)
                .arg("-inf")
                .arg(now - ACTIVE_WINDOW_MS)
                .ignore()
                .cmd("PEXPIRE")
                .arg(&key)
                .arg(ACTIVE_WINDOW_MS * 2)
                .ignore()
                .cmd("ZRANGE")
                .arg(&key)
                .arg(0)
                .arg(-1);
            let read = pipe.query_async::<(Vec<String>,)>(&mut connection);
            if let Ok(Ok((members,))) = tokio::time::timeout(REDIS_TIMEOUT, read).await {
                return sum(&members);
            }
        }
        let mut local = self.local.lock().unwrap();
        let active = local.active.entry(group.to_string()).or_default();
        active.insert(member, now);
        active.retain(|_, at| *at > now - ACTIVE_WINDOW_MS);
        let members: Vec<String> = active.keys().cloned().collect();
        sum(&members)
    }
}

fn window_of(key: &str, now: i64) -> i64 {
    let window = if key.ends_with(":tpd") { DAY_MS } else { MINUTE_MS };
    now - now.rem_euclid(window)
}

fn refused(what: String, retry: Duration) -> LvError {
    LvError::new(ErrorKind::RateLimit, what).with_retry_after(Some(retry))
}

/// Checks a request's limits and holds what it needs until it finishes.
pub(crate) async fn check(
    state: &AppState,
    auth: &AuthContext,
    target: &str,
    raw: Option<&Value>,
) -> Result<(), LvError> {
    let (Some(engine), Some(store)) = (&state.rate_limits, &state.store) else {
        return Ok(());
    };
    let details = auth.note.snapshot();
    // Token counting and the like reach the same admission without being model calls.
    if !details.metered {
        return Ok(());
    }
    let mut entities = crate::budgets::entities_for(auth, details.end_user.as_deref(), &details.tags);
    entities.extend(details.access_groups.iter().map(|g| ("access_group".to_string(), g.clone())));
    let limits = engine.limits_of(store, &entities).await?;
    let mut applicable: Vec<Arc<RateLimit>> = limits.into_iter().filter(|l| budget_applies(&l.model, target)).collect();
    if applicable.is_empty() {
        return Ok(());
    }
    applicable.sort_by_key(|l| l.id);
    applicable.dedup_by_key(|l| l.id);

    let reserved = tokens_reserved(raw, engine.config.output_reservation);
    let lease = Uuid::new_v4().to_string();
    let mut items = vec![];
    let mut labels: Vec<(Arc<RateLimit>, &'static str)> = vec![];
    for limit in &applicable {
        let hard = limit.limit_type == "guaranteed";
        let key = |field: &str| format!("{}:{}:{field}", engine.prefix, limit.id);
        let window = |field: &str, value: i64, width: i64, cost: i64, exact: bool| Item {
            key: key(field),
            limit: value,
            hard,
            window: Some(width),
            cost: Some(cost),
            exact,
            lease_ms: None,
            lease: None,
        };
        let mut add = |item: Item, label: &'static str| {
            items.push(item);
            labels.push((limit.clone(), label));
        };
        match limit.rpm {
            Some(rpm) => add(window("rpm", rpm, MINUTE_MS, 1, false), "requests per minute"),
            // A dynamic limit still needs to know how much this subject is asking for.
            None if limit.limit_type == "dynamic" => {
                add(window("rpm", i64::MAX / 2, MINUTE_MS, 1, false), "requests per minute")
            }
            None => {}
        }
        if let Some(tpm) = limit.tpm {
            add(window("tpm", tpm, MINUTE_MS, reserved, false), "tokens per minute");
        }
        if let Some(tpd) = limit.tpd {
            add(window("tpd", tpd, DAY_MS, reserved, false), "tokens per day");
        }
        if let (Some(most), Some(session)) = (limit.max_session_requests, details.session_id.as_deref()) {
            let item = Item {
                key: format!("{}:s:{session}", key("session")),
                hard: true,
                ..window("", most, SESSION_MS, 1, true)
            };
            add(item, "requests in this session");
        }
        if let Some(parallel) = limit.max_parallel {
            add(
                Item {
                    key: key("parallel"),
                    limit: i64::from(parallel),
                    hard: true,
                    window: None,
                    cost: None,
                    exact: false,
                    lease_ms: Some(engine.config.parallel_lease_secs as i64 * 1000),
                    lease: Some(lease.clone()),
                },
                "parallel requests",
            );
        }
    }
    if items.is_empty() {
        return Ok(());
    }
    let now = now_ms();
    let (checked, local, share) = engine.run(now, &items).await?;
    if checked.blocked >= 0 {
        let (limit, label) = &labels[checked.blocked as usize];
        let at_window = items[checked.blocked as usize].window.unwrap_or(1000);
        let retry = Duration::from_millis((at_window - now.rem_euclid(at_window)).max(1000) as u64);
        return Err(refused(
            format!(
                "the limit of {} on {label} for this {} has been reached",
                limit_value(limit, label),
                noun(&limit.entity_type)
            ),
            retry,
        ));
    }
    let hold = LimitHold {
        tokens: items
            .iter()
            .filter(|i| i.key.ends_with(":tpm") || i.key.ends_with(":tpd"))
            .map(|i| (i.key.clone(), i.cost.unwrap_or(0)))
            .collect(),
        leases: items.iter().filter_map(|i| Some((i.key.clone(), i.lease.clone()?))).collect(),
        local,
    };
    // Limits that yield when there is room are judged here, against how busy the model is. If a model
    // states no capacity, there is no telling whether it has room, so these hold like any other limit.
    let mut load = None;
    for limit in applicable.iter().filter(|l| l.limit_type != "guaranteed") {
        if load.is_none() {
            load = Some(state.engine.group_load(target).await.unwrap_or((0, 0)));
        }
        let (busy, capacity) = load.unwrap_or((0, 0));
        let of_limit = |item: &(usize, &(Arc<RateLimit>, &'static str))| item.1.0.id == limit.id;
        let past_a_limit = labels.iter().enumerate().filter(|item| of_limit(item)).any(|(i, (held, label))| {
            let used = checked.values.get(i).copied().unwrap_or(0);
            let declared = limit_value(held, label) > 0;
            declared && used > 0 && used + items[i].cost.unwrap_or(1) > limit_value(held, label)
        });
        let (saturated, over) = if capacity == 0 {
            (true, past_a_limit)
        } else if limit.limit_type == "best_effort" {
            (busy as f64 >= capacity as f64 * engine.config.saturation, past_a_limit)
        } else {
            let weight = i64::from(limit.priority_weight);
            let total = engine.active_weight(target, &limit.id.to_string(), weight, now).await;
            let requests =
                labels.iter().position(|(held, label)| held.id == limit.id && *label == "requests per minute");
            let used = requests.and_then(|i| checked.values.get(i)).copied().unwrap_or(0);
            (
                busy as f64 >= capacity as f64 * engine.config.saturation,
                used as f64 >= dynamic_share(capacity, weight, total),
            )
        };
        if over && saturated {
            engine.finish(hold, 0, |key| window_of(key, now)).await;
            return Err(refused(
                format!("`{target}` is busy, and this {} has used its share of it", noun(&limit.entity_type)),
                Duration::from_secs(1),
            ));
        }
    }
    let view = view_of(&applicable, &labels, &checked.values, share, reserved);
    auth.note.update(|note| {
        note.limit_hold = Some((hold, now));
        note.limit_view = Some(view);
    });
    Ok(())
}

fn limit_value(limit: &RateLimit, label: &str) -> i64 {
    match label {
        "requests per minute" => limit.rpm.unwrap_or(0),
        "tokens per minute" => limit.tpm.unwrap_or(0),
        "tokens per day" => limit.tpd.unwrap_or(0),
        "requests in this session" => limit.max_session_requests.unwrap_or(0),
        _ => i64::from(limit.max_parallel.unwrap_or(0)),
    }
}

fn noun(entity_type: &str) -> &str {
    match entity_type {
        "team_member" => "team member",
        "organization_member" => "organization member",
        "customer" => "end user",
        "access_group" => "access group",
        other => other,
    }
}

fn view_of(
    _limits: &[Arc<RateLimit>],
    labels: &[(Arc<RateLimit>, &'static str)],
    values: &[i64],
    share: f64,
    reserved: i64,
) -> LimitView {
    let mut view = LimitView::default();
    for ((limit, label), used) in labels.iter().zip(values) {
        let most = limit_value(limit, label);
        let most = ((most as f64 * share).ceil()) as i64;
        match *label {
            "requests per minute" if limit.rpm.is_some() => {
                let left = (most - used - 1).max(0);
                if view.remaining_requests.is_none_or(|r| left < r) {
                    view.remaining_requests = Some(left);
                    view.limit_requests = Some(most);
                }
            }
            "tokens per minute" => {
                let left = (most - used - reserved).max(0);
                if view.remaining_tokens.is_none_or(|r| left < r) {
                    view.remaining_tokens = Some(left);
                    view.limit_tokens = Some(most);
                }
            }
            _ => {}
        }
    }
    view
}

/// Gives back what a finished request held, and corrects its tokens to what it used.
pub(crate) async fn settle(state: Arc<AppState>, auth: Arc<AuthContext>, tokens_used: u64) {
    let Some(engine) = &state.rate_limits else {
        return;
    };
    let mut held = None;
    auth.note.update(|note| held = note.limit_hold.take());
    if let Some((hold, at)) = held {
        engine.finish(hold, tokens_used, |key| window_of(key, at)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(key: &str, limit: i64, cost: i64) -> Item {
        Item {
            key: key.into(),
            limit,
            hard: true,
            window: Some(MINUTE_MS),
            cost: Some(cost),
            exact: false,
            lease_ms: None,
            lease: None,
        }
    }

    fn lease(key: &str, limit: i64, id: &str) -> Item {
        Item {
            key: key.into(),
            limit,
            hard: true,
            window: None,
            cost: None,
            exact: false,
            lease_ms: Some(1000),
            lease: Some(id.into()),
        }
    }

    #[test]
    fn nothing_is_counted_unless_everything_passes() {
        let mut counters = LocalCounters::default();
        let start = 6_000_000;
        assert_eq!(counters.check(start, &[window("a", 2, 1), window("b", 5, 1)]).blocked, -1);
        assert_eq!(counters.check(start, &[window("a", 2, 1), window("b", 5, 1)]).blocked, -1);
        assert_eq!(counters.check(start, &[window("b", 5, 1), window("a", 2, 1)]).blocked, 1, "a is full");
        // `b` was checked first in that refused request, and must not have been counted.
        let values = counters.check(start, &[window("b", 5, 1)]).values;
        assert_eq!(values, [2]);
    }

    #[test]
    fn windows_slide_rather_than_reset_at_the_minute() {
        let mut counters = LocalCounters::default();
        let start = 6_000_000;
        assert_eq!(counters.check(start, &[window("a", 10, 10)]).blocked, -1);
        // Half a minute into the next window, half of the last one still counts.
        let half = start + MINUTE_MS + MINUTE_MS / 2;
        assert_eq!(counters.check(half, &[window("a", 10, 6)]).blocked, 0, "5 still count");
        assert_eq!(counters.check(half, &[window("a", 10, 5)]).blocked, -1);
        // Two windows on, nothing does.
        assert_eq!(counters.check(start + 3 * MINUTE_MS, &[window("a", 10, 10)]).blocked, -1);
    }

    #[test]
    fn a_large_first_request_is_let_through_rather_than_refused_forever() {
        let mut counters = LocalCounters::default();
        assert_eq!(counters.check(6_000_000, &[window("a", 10, 500)]).blocked, -1);
        assert_eq!(counters.check(6_000_000, &[window("a", 10, 1)]).blocked, 0, "but nothing after it");
    }

    #[test]
    fn leases_are_slots_that_run_out() {
        let mut counters = LocalCounters::default();
        assert_eq!(counters.check(1000, &[lease("p", 1, "a")]).blocked, -1);
        assert_eq!(counters.check(1500, &[lease("p", 1, "b")]).blocked, 0);
        // The first holder never came back; its lease has run out.
        assert_eq!(counters.check(2500, &[lease("p", 1, "b")]).blocked, -1);
    }

    #[test]
    fn shares_follow_weight() {
        assert_eq!(dynamic_share(100, 3, 4), 75.0);
        assert_eq!(dynamic_share(100, 1, 4), 25.0);
        assert_eq!(dynamic_share(100, 1, 0), 100.0);
    }

    #[test]
    fn tokens_are_estimated_from_the_request() {
        let raw = serde_json::json!({"messages": "x".repeat(400), "max_tokens": 100});
        let prompt = raw.to_string().len() as i64 / 4;
        assert_eq!(tokens_reserved(Some(&raw), 0.5), prompt + 50);
        assert_eq!(tokens_reserved(None, 0.5), 0);
    }
}
