//! In Redis or Valkey, which expire entries by themselves and evict as they are configured to: one
//! server, a master found through Sentinel, or a cluster, over TLS where the URLs say `rediss://`.

use std::time::Duration;

use async_trait::async_trait;
use futures::future::join_all;
use redis::{
    Client, Cmd, FromRedisValue, RedisError, RedisResult, TlsCertificates, Value as RedisValue,
    aio::{ConnectionManager, MultiplexedConnection},
    cluster::ClusterClientBuilder,
    cluster_async::ClusterConnection,
    cluster_routing::{RoutingInfo, SingleNodeRoutingInfo},
    sentinel::{SentinelClient, SentinelNodeConnectionInfo, SentinelServerType},
};
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use crate::{CacheBackend, CacheError, CacheResult, valid_prefix};

/// Facts `INFO` gives that are of use and say nothing about the machine or how Redis was started.
const INFO_FIELDS: &[&str] = &[
    "redis_version",
    "valkey_version",
    "redis_mode",
    // Valkey 9 and later say `server_mode` instead.
    "server_mode",
    "used_memory",
    "used_memory_human",
    "maxmemory",
    "maxmemory_policy",
];

/// How long a connection may take to open, so that an unreachable server is a quick miss.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Where the cache's Redis is, and how to reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedisTarget {
    /// One server.
    Standalone { url: String },
    /// Whichever server the sentinels say is the master of `master`. The sentinels' URLs carry
    /// their own credentials; the master's are given here.
    Sentinel { sentinels: Vec<String>, master: String, username: Option<String>, password: Option<String>, tls: bool },
    /// A cluster, found from any of its nodes. Credentials are those in the first URL.
    Cluster { nodes: Vec<String> },
}

/// How a server's certificate is checked when TLS is used.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RedisTls {
    /// A PEM certificate authority to trust instead of the system's, for a private one.
    pub ca_pem: Option<Vec<u8>>,
}

/// Says what kind of failure this was: Redis's errors can quote the address, and with it a password.
fn failed(e: RedisError) -> CacheError {
    CacheError(format!("redis cache: {:?}", e.kind()))
}

/// A master found through Sentinel. When it stops answering as a master, as after a failover, the
/// sentinels are asked again and the command is tried once more on whatever they now name.
struct SentinelLink {
    client: Mutex<SentinelClient>,
    current: Mutex<Option<MultiplexedConnection>>,
}

/// Makes ring the process's TLS provider unless one was chosen already: the Redis client takes the
/// process's choice, and with more than one provider built in rustls panics rather than guess.
fn choose_tls_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // Losing a race to another thread choosing at the same moment is fine: one was chosen.
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

/// Whether a failure could mean the master has moved, so that asking the sentinels again may help.
fn master_may_have_moved(e: &RedisError) -> bool {
    e.is_io_error()
        || e.is_connection_dropped()
        || e.is_connection_refusal()
        || e.is_timeout()
        || e.kind() == redis::ErrorKind::ReadOnly
}

impl SentinelLink {
    async fn connection(&self) -> RedisResult<MultiplexedConnection> {
        let mut current = self.current.lock().await;
        if let Some(connection) = current.as_ref() {
            return Ok(connection.clone());
        }
        let connection = tokio::time::timeout(CONNECT_TIMEOUT, self.client.lock().await.get_async_connection())
            .await
            .map_err(|_| RedisError::from((redis::ErrorKind::IoError, "timed out finding the master")))??;
        *current = Some(connection.clone());
        Ok(connection)
    }

    async fn forget(&self) {
        *self.current.lock().await = None;
    }

    async fn query<T: FromRedisValue>(&self, cmd: &Cmd) -> RedisResult<T> {
        match cmd.query_async(&mut self.connection().await?).await {
            Err(e) if master_may_have_moved(&e) => {
                self.forget().await;
                cmd.query_async(&mut self.connection().await?).await
            }
            done => done,
        }
    }
}

enum Link {
    Standalone(Box<ConnectionManager>),
    Sentinel(Box<SentinelLink>),
    Cluster(ClusterConnection),
}

pub struct RedisCache {
    link: Link,
    prefix: String,
}

impl RedisCache {
    /// Over a connection the gateway already has to the `redis` section's server.
    pub fn new(connection: ConnectionManager, namespace: &str) -> Self {
        Self { link: Link::Standalone(Box::new(connection)), prefix: format!("{namespace}:cache:") }
    }

    /// Connects to `target`. Failures say only what kind they were, never the address.
    pub async fn connect(target: &RedisTarget, tls: &RedisTls, namespace: &str) -> CacheResult<Self> {
        choose_tls_provider();
        let certificates = || TlsCertificates { client_tls: None, root_cert: tls.ca_pem.clone() };
        let link = match target {
            RedisTarget::Standalone { url } => {
                let client = if url.starts_with("rediss://") && tls.ca_pem.is_some() {
                    Client::build_with_tls(url.as_str(), certificates())
                } else {
                    Client::open(url.as_str())
                }
                .map_err(failed)?;
                let manager = tokio::time::timeout(CONNECT_TIMEOUT, ConnectionManager::new(client))
                    .await
                    .map_err(|_| CacheError("redis cache: timed out connecting".into()))?
                    .map_err(failed)?;
                Link::Standalone(Box::new(manager))
            }
            RedisTarget::Sentinel { sentinels, master, username, password, tls: master_tls } => {
                if tls.ca_pem.is_some() {
                    return Err(CacheError(
                        "redis cache: a certificate authority of its own is not supported with sentinel".into(),
                    ));
                }
                let node = SentinelNodeConnectionInfo {
                    tls_mode: master_tls.then_some(redis::TlsMode::Secure),
                    redis_connection_info: Some(redis::RedisConnectionInfo {
                        db: 0,
                        username: username.clone(),
                        password: password.clone(),
                        protocol: redis::ProtocolVersion::RESP2,
                    }),
                };
                let urls: Vec<&str> = sentinels.iter().map(String::as_str).collect();
                let client = SentinelClient::build(urls, master.clone(), Some(node), SentinelServerType::Master)
                    .map_err(failed)?;
                let link = SentinelLink { client: Mutex::new(client), current: Mutex::new(None) };
                // Found now, so that a configuration that cannot work says so at start.
                link.connection().await.map_err(failed)?;
                Link::Sentinel(Box::new(link))
            }
            RedisTarget::Cluster { nodes } => {
                let urls: Vec<&str> = nodes.iter().map(String::as_str).collect();
                let mut builder = ClusterClientBuilder::new(urls)
                    .connection_timeout(CONNECT_TIMEOUT)
                    .response_timeout(CONNECT_TIMEOUT)
                    .retries(2);
                if tls.ca_pem.is_some() {
                    builder = builder.certs(certificates());
                }
                let client = builder.build().map_err(failed)?;
                Link::Cluster(client.get_async_connection().await.map_err(failed)?)
            }
        };
        Ok(Self { link, prefix: format!("{namespace}:cache:") })
    }

    fn stored(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }

    async fn query<T: FromRedisValue>(&self, cmd: &Cmd) -> RedisResult<T> {
        match &self.link {
            Link::Standalone(connection) => cmd.query_async(&mut (**connection).clone()).await,
            Link::Sentinel(link) => link.query(cmd).await,
            Link::Cluster(connection) => cmd.query_async(&mut connection.clone()).await,
        }
    }

    /// Where each of a cluster's slots is served from, once each.
    async fn cluster_masters(connection: &ClusterConnection) -> RedisResult<Vec<(String, u16)>> {
        let slots: Vec<RedisValue> = redis::cmd("CLUSTER").arg("SLOTS").query_async(&mut connection.clone()).await?;
        let mut masters = vec![];
        for range in slots {
            // [first slot, last slot, [host, port, id, …], replicas…]
            let RedisValue::Array(parts) = range else { continue };
            let Some(RedisValue::Array(master)) = parts.get(2) else { continue };
            let (Some(host), Some(port)) = (master.first(), master.get(1)) else { continue };
            let host: String = redis::from_redis_value(host)?;
            let port: u16 = redis::from_redis_value(port)?;
            if !masters.contains(&(host.clone(), port)) {
                masters.push((host, port));
            }
        }
        Ok(masters)
    }

    /// Finds and removes what matches a pattern, a batch at a time, without stopping Redis to do it.
    /// In a cluster each master is gone through in turn, and each key removed by itself, since the
    /// keys of one batch fall in different slots.
    async fn delete_matching(&self, pattern: &str) -> CacheResult<u64> {
        let scan = |cursor: u64| {
            let mut cmd = redis::cmd("SCAN");
            cmd.arg(cursor).arg("MATCH").arg(pattern).arg("COUNT").arg(500);
            cmd
        };
        let Link::Cluster(connection) = &self.link else {
            let mut removed = 0;
            let mut cursor = 0u64;
            loop {
                let (next, keys): (u64, Vec<String>) = self.query(&scan(cursor)).await.map_err(failed)?;
                if !keys.is_empty() {
                    let gone: u64 = self.query(redis::cmd("UNLINK").arg(&keys)).await.map_err(failed)?;
                    removed += gone;
                }
                if next == 0 {
                    return Ok(removed);
                }
                cursor = next;
            }
        };
        let mut removed = 0;
        for (host, port) in Self::cluster_masters(connection).await.map_err(failed)? {
            let mut cursor = 0u64;
            loop {
                let route = RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress { host: host.clone(), port });
                let reply = connection.clone().route_command(&scan(cursor), route).await.map_err(failed)?;
                let (next, keys): (u64, Vec<String>) = redis::from_redis_value(&reply).map_err(failed)?;
                let gone = join_all(keys.iter().map(|key| {
                    let mut connection = connection.clone();
                    async move { redis::cmd("UNLINK").arg(key).query_async::<u64>(&mut connection).await }
                }))
                .await;
                for one in gone {
                    removed += one.map_err(failed)?;
                }
                if next == 0 {
                    break;
                }
                cursor = next;
            }
        }
        Ok(removed)
    }
}

#[async_trait]
impl CacheBackend for RedisCache {
    fn name(&self) -> &'static str {
        "redis"
    }

    async fn get(&self, key: &str) -> CacheResult<Option<Vec<u8>>> {
        self.query(redis::cmd("GET").arg(self.stored(key))).await.map_err(failed)
    }

    async fn put(&self, key: &str, value: Vec<u8>, ttl: Duration) -> CacheResult<()> {
        let millis = (ttl.as_millis() as u64).max(1);
        self.query(redis::cmd("PSETEX").arg(self.stored(key)).arg(millis).arg(value)).await.map_err(failed)
    }

    async fn delete(&self, key: &str) -> CacheResult<bool> {
        let gone: u64 = self.query(redis::cmd("DEL").arg(self.stored(key))).await.map_err(failed)?;
        Ok(gone > 0)
    }

    async fn delete_prefix(&self, prefix: &str) -> CacheResult<u64> {
        if !valid_prefix(prefix) {
            return Err(CacheError("not a cache namespace".into()));
        }
        if prefix.is_empty() {
            return self.delete_matching(&format!("{}*", self.prefix)).await;
        }
        let exact = self.delete_matching(&format!("{}{prefix}/*", self.prefix)).await?;
        let under = self.delete_matching(&format!("{}{prefix}.*", self.prefix)).await?;
        Ok(exact + under)
    }

    async fn ping(&self) -> CacheResult<()> {
        let _: String = self.query(&redis::cmd("PING")).await.map_err(failed)?;
        Ok(())
    }

    async fn info(&self) -> CacheResult<Option<Value>> {
        let mut facts = Map::new();
        let text: String = match &self.link {
            // One master's view, and how many there are.
            Link::Cluster(connection) => {
                let masters = Self::cluster_masters(connection).await.map_err(failed)?;
                facts.insert("cluster_masters".into(), Value::from(masters.len()));
                let Some((host, port)) = masters.into_iter().next() else {
                    return Ok(Some(Value::Object(facts)));
                };
                let route = RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress { host, port });
                let reply = connection.clone().route_command(&redis::cmd("INFO"), route).await.map_err(failed)?;
                redis::from_redis_value(&reply).map_err(failed)?
            }
            _ => self.query(&redis::cmd("INFO")).await.map_err(failed)?,
        };
        for line in text.lines() {
            if let Some((name, value)) = line.split_once(':')
                && INFO_FIELDS.contains(&name)
            {
                facts.insert(name.to_string(), Value::String(value.trim().to_string()));
            }
        }
        Ok(Some(Value::Object(facts)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_does_not_quote_the_address() {
        let error = redis::RedisError::from((
            redis::ErrorKind::IoError,
            "cannot connect",
            "redis://user:hunter2@cache.internal:6379".to_string(),
        ));
        let told = failed(error).to_string();
        assert!(!told.contains("hunter2") && !told.contains("cache.internal"), "{told}");
    }

    #[test]
    fn only_failures_that_could_mean_a_failover_ask_the_sentinels_again() {
        let kind = |kind| RedisError::from((kind, "x"));
        assert!(master_may_have_moved(&kind(redis::ErrorKind::ReadOnly)));
        assert!(master_may_have_moved(&kind(redis::ErrorKind::IoError)));
        assert!(!master_may_have_moved(&kind(redis::ErrorKind::TypeError)));
        assert!(!master_may_have_moved(&kind(redis::ErrorKind::ResponseError)));
    }
}
