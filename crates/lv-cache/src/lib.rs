//! Where cached responses live, and what they are filed under (ARCHITECTURE.md §10).
//!
//! Only exact matches are served. A key hashes the tenant's namespace and the whole request, so a
//! backend holds nothing that says who asked or what. Backends are interchangeable: the suite in
//! `tests/backends.rs` runs against each of them.

mod azure;
mod disk;
mod key;
mod memory;
mod object;
mod redis_backend;
mod s3;

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

pub use azure::{AzureAuth, AzureTarget, azure_cache, azure_create_container, azure_writer};
pub use disk::DiskCache;
pub use key::{Entry, EntryInfo, Hasher, canonical, namespace_of_key, valid_key, valid_prefix};
pub use memory::MemoryCache;
pub use object::ObjectWriter;
pub use redis_backend::{RedisCache, RedisTarget, RedisTls};
pub use s3::{S3Target, s3_cache, s3_writer};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheError(pub String);

impl std::fmt::Display for CacheError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CacheError {}

pub type CacheResult<T> = Result<T, CacheError>;

/// Somewhere to keep cached responses. Keys have the form `namespace/hash` ([`valid_key`]).
#[async_trait]
pub trait CacheBackend: Send + Sync {
    fn name(&self) -> &'static str;

    async fn get(&self, key: &str) -> CacheResult<Option<Vec<u8>>>;

    async fn put(&self, key: &str, value: Vec<u8>, ttl: Duration) -> CacheResult<()>;

    /// Answers whether there was anything to remove.
    async fn delete(&self, key: &str) -> CacheResult<bool>;

    /// Removes a namespace and those under it ([`valid_prefix`]), or everything given an empty
    /// prefix. Answers how many entries went, where the backend can tell.
    async fn delete_prefix(&self, prefix: &str) -> CacheResult<u64>;

    async fn ping(&self) -> CacheResult<()>;

    /// Facts about the backend for its operators, with nothing secret in them.
    async fn info(&self) -> CacheResult<Option<Value>> {
        Ok(None)
    }

    /// Periodic housekeeping, for backends that do not expire or evict by themselves.
    async fn maintain(&self) -> CacheResult<()> {
        Ok(())
    }
}
