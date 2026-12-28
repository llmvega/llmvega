//! In this process, least recently used going first once the size limit is reached.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use moka::{Expiry, future::Cache};

use crate::{CacheBackend, CacheError, CacheResult, key::under_prefix};

#[derive(Clone)]
struct Stored {
    value: Arc<Vec<u8>>,
    ttl: Duration,
}

struct OwnLifetime;

impl Expiry<String, Stored> for OwnLifetime {
    fn expire_after_create(&self, _: &String, stored: &Stored, _: Instant) -> Option<Duration> {
        Some(stored.ttl)
    }
}

pub struct MemoryCache {
    entries: Cache<String, Stored>,
}

impl MemoryCache {
    pub fn new(max_bytes: u64) -> Self {
        let entries = Cache::builder()
            .max_capacity(max_bytes)
            .weigher(|key: &String, stored: &Stored| u32::try_from(key.len() + stored.value.len()).unwrap_or(u32::MAX))
            .expire_after(OwnLifetime)
            .support_invalidation_closures()
            .build();
        Self { entries }
    }
}

#[async_trait]
impl CacheBackend for MemoryCache {
    fn name(&self) -> &'static str {
        "memory"
    }

    async fn get(&self, key: &str) -> CacheResult<Option<Vec<u8>>> {
        Ok(self.entries.get(key).await.map(|stored| stored.value.as_ref().clone()))
    }

    async fn put(&self, key: &str, value: Vec<u8>, ttl: Duration) -> CacheResult<()> {
        self.entries.insert(key.to_string(), Stored { value: Arc::new(value), ttl }).await;
        Ok(())
    }

    async fn delete(&self, key: &str) -> CacheResult<bool> {
        Ok(self.entries.remove(key).await.is_some())
    }

    async fn delete_prefix(&self, prefix: &str) -> CacheResult<u64> {
        let matches = move |key: &str| key.split_once('/').is_some_and(|(n, _)| under_prefix(n, prefix));
        let found = self.entries.iter().filter(|(key, _)| matches(key)).count() as u64;
        let prefix = prefix.to_string();
        self.entries
            .invalidate_entries_if(move |key, _| key.split_once('/').is_some_and(|(n, _)| under_prefix(n, &prefix)))
            .map_err(|e| CacheError(e.to_string()))?;
        Ok(found)
    }

    async fn ping(&self) -> CacheResult<()> {
        Ok(())
    }
}
