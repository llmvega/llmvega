//! Redis/Valkey routing state shared by every gateway instance (ARCHITECTURE.md §8).
//!
//! Each state change is one Lua script, so concurrent instances never interleave a
//! read-modify-write. All keys share the `{<namespace>:rt}` hash tag, so in Redis Cluster they
//! live in one slot and multi-key scripts stay valid.

use std::time::Duration;

use redis::{
    Script,
    aio::{ConnectionManager, ConnectionManagerConfig},
};

use crate::backend::{
    BackendFuture, DeploymentSnapshot, FailurePolicy, HealthStatus, LATENCY_ALPHA, LEASE_TTL_MS, Outcome, StateBackend,
    minute_of,
};

const SNAPSHOT: &str = r#"
local P, now, minute = ARGV[1], tonumber(ARGV[2]), ARGV[3]
local out = {}
for i = 4, #ARGV do
  local id = ARGV[i]
  local lease, fail, dep = P..':lease:'..id, P..':fail:'..id, P..':dep:'..id
  redis.call('ZREMRANGEBYSCORE', lease, '-inf', now)
  redis.call('ZREMRANGEBYSCORE', fail, '-inf', now - 60000)
  local h = redis.call('HMGET', dep, 'lat', 'ttft', 'state', 'until', 'probes', 'health')
  local m = redis.call('HMGET', P..':min:'..id..':'..minute, 'req', 'tok')
  out[#out + 1] = {
    redis.call('ZCARD', lease), tonumber(h[1]) or false, tonumber(h[2]) or false,
    tonumber(h[3]) or 0, tonumber(h[4]) or 0, tonumber(h[5]) or 0,
    redis.call('ZCARD', fail), tonumber(m[1]) or 0, tonumber(m[2]) or 0, h[6] or false
  }
end
return cjson.encode(out)
"#;

const ACQUIRE: &str = r#"
local P, id, lease, now, ttl = ARGV[1], ARGV[2], ARGV[3], tonumber(ARGV[4]), tonumber(ARGV[5])
local lk, dep = P..':lease:'..id, P..':dep:'..id
redis.call('ZADD', lk, now + ttl, lease)
redis.call('PEXPIRE', lk, ttl)
local st = tonumber(redis.call('HGET', dep, 'state') or '0')
local untl = tonumber(redis.call('HGET', dep, 'until') or '0')
if st ~= 0 and untl <= now then
  redis.call('HSET', dep, 'state', 2)
  redis.call('HINCRBY', dep, 'probes', 1)
end
return 1
"#;

const SUCCESS: &str = r#"
local P, id, ms, ttft, alpha = ARGV[1], ARGV[2], tonumber(ARGV[3]), ARGV[4], tonumber(ARGV[5])
local dep = P..':dep:'..id
local field = (ttft == '1') and 'ttft' or 'lat'
local prev = tonumber(redis.call('HGET', dep, field) or '')
local v = prev and (prev * (1 - alpha) + ms * alpha) or ms
redis.call('HSET', dep, field, string.format('%.6f', v))
if tonumber(redis.call('HGET', dep, 'state') or '0') == 2 then
  local probes = tonumber(redis.call('HGET', dep, 'probes') or '0')
  redis.call('HSET', dep, 'state', 0, 'probes', math.max(0, probes - 1), 'cool', 0)
  redis.call('DEL', P..':fail:'..id)
end
return 1
"#;

const FAILURE: &str = r#"
local P, id, now = ARGV[1], ARGV[2], tonumber(ARGV[3])
local immediate, allowed, base, maxc, group = ARGV[4], tonumber(ARGV[5]), tonumber(ARGV[6]), tonumber(ARGV[7]), tonumber(ARGV[8])
local fail, dep = P..':fail:'..id, P..':dep:'..id
local seq = redis.call('INCR', P..':failseq')
redis.call('ZADD', fail, now, now..':'..seq)
redis.call('ZREMRANGEBYSCORE', fail, '-inf', now - 60000)
redis.call('PEXPIRE', fail, 120000)
if group <= 1 or base == 0 then return 0 end
local st = tonumber(redis.call('HGET', dep, 'state') or '0')
local cool = tonumber(redis.call('HGET', dep, 'cool') or '0')
if st == 2 then
  local probes = tonumber(redis.call('HGET', dep, 'probes') or '0')
  local nxt = math.max(math.min(math.max(cool, base) * 2, maxc), base)
  redis.call('HSET', dep, 'state', 1, 'until', now + nxt, 'cool', nxt, 'probes', math.max(0, probes - 1))
elseif st == 0 and (immediate == '1' or redis.call('ZCARD', fail) > allowed) then
  redis.call('HSET', dep, 'state', 1, 'until', now + base, 'cool', base)
end
return 1
"#;

/// One round trip at the end of an attempt: usage, outcome and (optionally) lease release.
const COMPLETE: &str = r#"
local P, id, now, minute, lease, release, kind = ARGV[1], ARGV[2], tonumber(ARGV[3]), ARGV[4], ARGV[5], ARGV[6], ARGV[7]
local dep, fail = P..':dep:'..id, P..':fail:'..id
local mk = P..':min:'..id..':'..minute
redis.call('HINCRBY', mk, 'req', 1)
redis.call('PEXPIRE', mk, 120000)
local st = tonumber(redis.call('HGET', dep, 'state') or '0')
local probes = tonumber(redis.call('HGET', dep, 'probes') or '0')
if kind == 'success' then
  local ms, ttft, alpha = tonumber(ARGV[8]), ARGV[9], tonumber(ARGV[10])
  local field = (ttft == '1') and 'ttft' or 'lat'
  local prev = tonumber(redis.call('HGET', dep, field) or '')
  local v = prev and (prev * (1 - alpha) + ms * alpha) or ms
  redis.call('HSET', dep, field, string.format('%.6f', v))
  if st == 2 then
    redis.call('HSET', dep, 'state', 0, 'probes', math.max(0, probes - 1), 'cool', 0)
    redis.call('DEL', fail)
  end
elseif kind == 'failure' then
  local immediate, allowed, base, maxc, group = ARGV[8], tonumber(ARGV[9]), tonumber(ARGV[10]), tonumber(ARGV[11]), tonumber(ARGV[12])
  local seq = redis.call('INCR', P..':failseq')
  redis.call('ZADD', fail, now, now..':'..seq)
  redis.call('ZREMRANGEBYSCORE', fail, '-inf', now - 60000)
  redis.call('PEXPIRE', fail, 120000)
  if group > 1 and base > 0 then
    local cool = tonumber(redis.call('HGET', dep, 'cool') or '0')
    if st == 2 then
      local nxt = math.max(math.min(math.max(cool, base) * 2, maxc), base)
      redis.call('HSET', dep, 'state', 1, 'until', now + nxt, 'cool', nxt, 'probes', math.max(0, probes - 1))
    elseif st == 0 and (immediate == '1' or redis.call('ZCARD', fail) > allowed) then
      redis.call('HSET', dep, 'state', 1, 'until', now + base, 'cool', base)
    end
  end
elseif st == 2 then
  redis.call('HSET', dep, 'probes', math.max(0, probes - 1))
end
if release == '1' then
  redis.call('ZREM', P..':lease:'..id, lease)
end
return 1
"#;

const NEUTRAL: &str = r#"
local dep = ARGV[1]..':dep:'..ARGV[2]
if tonumber(redis.call('HGET', dep, 'state') or '0') == 2 then
  local probes = tonumber(redis.call('HGET', dep, 'probes') or '0')
  redis.call('HSET', dep, 'probes', math.max(0, probes - 1))
end
return 1
"#;

const USAGE: &str = r#"
local k = ARGV[1]..':min:'..ARGV[2]..':'..ARGV[3]
redis.call('HINCRBY', k, 'req', ARGV[4])
redis.call('HINCRBY', k, 'tok', ARGV[5])
redis.call('PEXPIRE', k, 120000)
return 1
"#;

struct Scripts {
    snapshot: Script,
    acquire: Script,
    success: Script,
    failure: Script,
    neutral: Script,
    usage: Script,
    complete: Script,
}

pub struct RedisBackend {
    breaker: RedisBreaker,
    conn: ConnectionManager,
    prefix: String,
    scripts: Scripts,
}

impl std::fmt::Debug for RedisBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisBackend").field("prefix", &self.prefix).finish_non_exhaustive()
    }
}

fn err(e: redis::RedisError) -> String {
    format!("redis: {e}")
}

/// How long Redis may take. Requests wait on it, so an outage must cost little: the defaults would
/// hold each call for many seconds of reconnecting, and a silent network for ever.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const RESPONSE_TIMEOUT: Duration = Duration::from_millis(500);
const BREAKER_OPEN: Duration = Duration::from_secs(3);

/// Makes ring the process's TLS provider unless one was chosen already. The Redis client takes
/// whatever the process has chosen, and with more than one provider built in (other crates bring
/// their own) rustls refuses to guess and panics on the first `rediss://` connection.
pub fn choose_tls_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // Losing a race to another thread choosing at the same moment is fine: one was chosen.
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

/// A connection to Redis with bounded waits, which everything that uses Redis on a request's path shares.
pub async fn redis_connection(url: &str) -> Result<ConnectionManager, String> {
    redis_connection_waiting(url, RESPONSE_TIMEOUT).await
}

/// The same for what is not on a request's path and blocks on purpose, such as reading a stream.
pub async fn redis_connection_waiting(url: &str, response_timeout: Duration) -> Result<ConnectionManager, String> {
    choose_tls_provider();
    let client = redis::Client::open(url).map_err(err)?;
    let config = ConnectionManagerConfig::new()
        .set_connection_timeout(CONNECT_TIMEOUT)
        .set_response_timeout(response_timeout)
        .set_number_of_retries(1)
        .set_factor(50);
    ConnectionManager::new_with_config(client, config).await.map_err(err)
}

/// After Redis fails to answer, stops asking for a moment, so that a request making several calls
/// does not wait for each of them to fail.
#[derive(Debug, Default)]
pub struct RedisBreaker(std::sync::Mutex<Option<std::time::Instant>>);

impl RedisBreaker {
    pub fn is_open(&self) -> bool {
        self.0.lock().unwrap().is_some_and(|until| std::time::Instant::now() < until)
    }

    pub fn trip(&self) {
        *self.0.lock().unwrap() = Some(std::time::Instant::now() + BREAKER_OPEN);
    }

    /// Whether this error means Redis cannot be reached, rather than that a command was wrong.
    pub fn note(&self, e: &redis::RedisError) {
        if e.is_io_error() || e.is_timeout() || e.is_connection_dropped() || e.is_connection_refusal() {
            self.trip();
        }
    }
}

impl RedisBackend {
    fn conn(&self) -> Result<ConnectionManager, String> {
        if self.breaker.is_open() {
            return Err("redis: not answering".into());
        }
        Ok(self.conn.clone())
    }

    fn failed(&self, e: redis::RedisError) -> String {
        self.breaker.note(&e);
        err(e)
    }

    /// Connects to `url` (`redis://`, `rediss://`). `namespace` isolates deployments that share
    /// one Redis (and tests from each other).
    pub async fn connect(url: &str, namespace: &str) -> Result<Self, String> {
        let conn = redis_connection(url).await?;
        Ok(Self {
            conn,
            breaker: RedisBreaker::default(),
            prefix: format!("{{{namespace}:rt}}"),
            scripts: Scripts {
                snapshot: Script::new(SNAPSHOT),
                acquire: Script::new(ACQUIRE),
                success: Script::new(SUCCESS),
                failure: Script::new(FAILURE),
                neutral: Script::new(NEUTRAL),
                usage: Script::new(USAGE),
                complete: Script::new(COMPLETE),
            },
        })
    }
}

fn parse_snapshot(v: &serde_json::Value) -> DeploymentSnapshot {
    let n = |i: usize| v.get(i).and_then(serde_json::Value::as_f64).unwrap_or(0.0);
    let opt = |i: usize| v.get(i).and_then(serde_json::Value::as_f64);
    DeploymentSnapshot {
        in_flight: n(0) as u32,
        latency_ms: opt(1),
        ttft_ms: opt(2),
        breaker: match n(3) as u8 {
            1 => crate::backend::BreakerState::Open,
            2 => crate::backend::BreakerState::HalfOpen,
            _ => crate::backend::BreakerState::Closed,
        },
        open_until_ms: n(4) as u64,
        probes_in_flight: n(5) as u32,
        recent_failures: n(6) as u32,
        minute_requests: n(7) as u64,
        minute_tokens: n(8) as u64,
        health: v.get(9).and_then(serde_json::Value::as_str).and_then(|s| serde_json::from_str(s).ok()),
    }
}

impl StateBackend for RedisBackend {
    fn snapshot<'a>(&'a self, ids: &'a [String], now: u64) -> BackendFuture<'a, Vec<DeploymentSnapshot>> {
        Box::pin(async move {
            let mut inv = self.scripts.snapshot.prepare_invoke();
            inv.arg(&self.prefix).arg(now).arg(minute_of(now));
            for id in ids {
                inv.arg(id);
            }
            let json: String = inv.invoke_async(&mut self.conn()?).await.map_err(|e| self.failed(e))?;
            let rows: Vec<serde_json::Value> = serde_json::from_str(&json).map_err(|e| e.to_string())?;
            Ok(rows.iter().map(parse_snapshot).collect())
        })
    }

    fn acquire<'a>(&'a self, id: &'a str, lease: u64, now: u64) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let _: i64 = self
                .scripts
                .acquire
                .prepare_invoke()
                .arg(&self.prefix)
                .arg(id)
                .arg(lease)
                .arg(now)
                .arg(LEASE_TTL_MS)
                .invoke_async(&mut self.conn()?)
                .await
                .map_err(|e| self.failed(e))?;
            Ok(())
        })
    }

    fn release<'a>(&'a self, id: &'a str, lease: u64) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let _: i64 = redis::cmd("ZREM")
                .arg(format!("{}:lease:{id}", self.prefix))
                .arg(lease)
                .query_async(&mut self.conn()?)
                .await
                .map_err(|e| self.failed(e))?;
            Ok(())
        })
    }

    fn record_success<'a>(&'a self, id: &'a str, latency_ms: f64, ttft: bool, _now: u64) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let _: i64 = self
                .scripts
                .success
                .prepare_invoke()
                .arg(&self.prefix)
                .arg(id)
                .arg(latency_ms)
                .arg(if ttft { "1" } else { "0" })
                .arg(LATENCY_ALPHA)
                .invoke_async(&mut self.conn()?)
                .await
                .map_err(|e| self.failed(e))?;
            Ok(())
        })
    }

    fn record_failure<'a>(&'a self, id: &'a str, p: FailurePolicy, now: u64) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let base = p.cooldown.max(p.retry_after.unwrap_or_default()).as_millis() as u64;
            let base = if p.cooldown.is_zero() { 0 } else { base };
            let _: i64 = self
                .scripts
                .failure
                .prepare_invoke()
                .arg(&self.prefix)
                .arg(id)
                .arg(now)
                .arg(if p.immediate { "1" } else { "0" })
                .arg(p.allowed_fails)
                .arg(base)
                .arg(p.max_cooldown.as_millis() as u64)
                .arg(p.group_size)
                .invoke_async(&mut self.conn()?)
                .await
                .map_err(|e| self.failed(e))?;
            Ok(())
        })
    }

    fn record_neutral<'a>(&'a self, id: &'a str) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let _: i64 = self
                .scripts
                .neutral
                .prepare_invoke()
                .arg(&self.prefix)
                .arg(id)
                .invoke_async(&mut self.conn()?)
                .await
                .map_err(|e| self.failed(e))?;
            Ok(())
        })
    }

    fn record_usage<'a>(&'a self, id: &'a str, requests: u64, tokens: u64, now: u64) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let _: i64 = self
                .scripts
                .usage
                .prepare_invoke()
                .arg(&self.prefix)
                .arg(id)
                .arg(minute_of(now))
                .arg(requests)
                .arg(tokens)
                .invoke_async(&mut self.conn()?)
                .await
                .map_err(|e| self.failed(e))?;
            Ok(())
        })
    }

    fn next_round_robin<'a>(&'a self, group: &'a str) -> BackendFuture<'a, u64> {
        Box::pin(async move {
            let n: u64 = redis::cmd("INCR")
                .arg(format!("{}:rr:{group}", self.prefix))
                .query_async(&mut self.conn()?)
                .await
                .map_err(|e| self.failed(e))?;
            Ok(n.saturating_sub(1))
        })
    }

    fn complete<'a>(
        &'a self,
        id: &'a str,
        lease: u64,
        outcome: Outcome,
        release: bool,
        now: u64,
    ) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let mut inv = self.scripts.complete.prepare_invoke();
            inv.arg(&self.prefix).arg(id).arg(now).arg(minute_of(now)).arg(lease).arg(if release { "1" } else { "0" });
            match outcome {
                Outcome::Success { latency_ms, ttft } => {
                    inv.arg("success").arg(latency_ms).arg(if ttft { "1" } else { "0" }).arg(LATENCY_ALPHA);
                }
                Outcome::Failure(p) => {
                    let base = if p.cooldown.is_zero() {
                        0
                    } else {
                        p.cooldown.max(p.retry_after.unwrap_or_default()).as_millis() as u64
                    };
                    inv.arg("failure")
                        .arg(if p.immediate { "1" } else { "0" })
                        .arg(p.allowed_fails)
                        .arg(base)
                        .arg(p.max_cooldown.as_millis() as u64)
                        .arg(p.group_size);
                }
                Outcome::Neutral => {
                    inv.arg("neutral");
                }
            }
            let _: i64 = inv.invoke_async(&mut self.conn()?).await.map_err(|e| self.failed(e))?;
            Ok(())
        })
    }

    fn set_health<'a>(&'a self, id: &'a str, health: HealthStatus) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let json = serde_json::to_string(&health).map_err(|e| e.to_string())?;
            let _: i64 = redis::cmd("HSET")
                .arg(format!("{}:dep:{id}", self.prefix))
                .arg("health")
                .arg(json)
                .query_async(&mut self.conn()?)
                .await
                .map_err(|e| self.failed(e))?;
            Ok(())
        })
    }
}

/// Runs the backend contract against a real server when `LV_TEST_REDIS_URL` is set.
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn redis_backend_satisfies_contract() {
        let Ok(url) = std::env::var("LV_TEST_REDIS_URL") else {
            eprintln!("skipping: LV_TEST_REDIS_URL not set");
            return;
        };
        let ns = format!("lvtest{}", std::process::id());
        let b = RedisBackend::connect(&url, &ns).await.expect("connect");
        crate::backend::contract::run(&b, "").await;
    }
}
