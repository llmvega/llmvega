//! What the object-store backends (S3 and Azure Blob) have in common. A store keeps an object until
//! it is removed and knows nothing of lifetimes, so each entry carries its expiry in its metadata: a
//! read past it is a miss, and housekeeping removes what has expired and then, past the size limit,
//! the oldest. A store's own lifecycle rules can be added as a backstop, but are not needed.

use std::{
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use futures::{StreamExt, stream};

use crate::{CacheBackend, CacheError, CacheResult, valid_key, valid_prefix};

/// Housekeeping lists the whole store, so it runs at most this often however often it is asked.
const MAINTAIN_EVERY: Duration = Duration::from_secs(600);

/// How many removals are in flight at once.
const REMOVING_AT_ONCE: usize = 16;

/// Where entries go when the configuration names no prefix of its own.
pub(crate) const DEFAULT_PREFIX: &str = "llmvega-cache";

pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// One object as a listing gives it.
#[derive(Debug, Clone)]
pub(crate) struct Listed {
    pub(crate) name: String,
    pub(crate) size: u64,
    /// Milliseconds since the epoch.
    pub(crate) modified_ms: u64,
    /// When the listing carries metadata; otherwise expiry is judged by age.
    pub(crate) expires_ms: Option<u64>,
}

/// The operations a store needs to offer. Names are whole object names, prefix included.
#[async_trait]
pub(crate) trait ObjectStore: Send + Sync {
    /// The object and the expiry it was written with.
    async fn get(&self, name: &str) -> CacheResult<Option<(Vec<u8>, Option<u64>)>>;
    /// With an expiry for a cache entry; without one for what is kept until removed.
    async fn put(&self, name: &str, body: Vec<u8>, expires_ms: Option<u64>) -> CacheResult<()>;
    async fn delete(&self, name: &str) -> CacheResult<bool>;
    async fn list(&self, prefix: &str) -> CacheResult<Vec<Listed>>;
    async fn ping(&self) -> CacheResult<()>;
}

pub(crate) struct ObjectCache<S> {
    store: S,
    name: &'static str,
    prefix: String,
    max_bytes: u64,
    /// The longest any entry can live, for judging the expiry of what a listing gives no metadata for.
    max_age: Duration,
    last_maintained: Mutex<Option<Instant>>,
}

impl<S: ObjectStore> ObjectCache<S> {
    pub(crate) fn new(store: S, name: &'static str, prefix: &str, max_bytes: u64, max_age: Duration) -> Self {
        let prefix = prefix.trim_matches('/');
        let prefix = if prefix.is_empty() { DEFAULT_PREFIX } else { prefix };
        Self { store, name, prefix: prefix.to_string(), max_bytes, max_age, last_maintained: Mutex::new(None) }
    }

    fn object(&self, key: &str) -> CacheResult<String> {
        if !valid_key(key) {
            return Err(CacheError(format!("{} cache: not a cache key", self.name)));
        }
        Ok(format!("{}/{key}", self.prefix))
    }

    fn expired(&self, listed: &Listed, now: u64) -> bool {
        match listed.expires_ms {
            Some(expires) => expires <= now,
            None => listed.modified_ms.saturating_add(self.max_age.as_millis() as u64) <= now,
        }
    }

    /// Removes each, a few at a time, and says how many were there to remove.
    async fn remove_all(&self, names: Vec<String>) -> CacheResult<u64> {
        let results: Vec<CacheResult<bool>> = stream::iter(names)
            .map(|name| async move { self.store.delete(&name).await })
            .buffer_unordered(REMOVING_AT_ONCE)
            .collect()
            .await;
        let mut removed = 0;
        for result in results {
            removed += u64::from(result?);
        }
        Ok(removed)
    }
}

#[async_trait]
impl<S: ObjectStore> CacheBackend for ObjectCache<S> {
    fn name(&self) -> &'static str {
        self.name
    }

    async fn get(&self, key: &str) -> CacheResult<Option<Vec<u8>>> {
        let name = self.object(key)?;
        match self.store.get(&name).await? {
            Some((_, Some(expires))) if expires <= now_ms() => {
                // Gone already as far as anyone asking is concerned; removing it is only tidying.
                let _ = self.store.delete(&name).await;
                Ok(None)
            }
            found => Ok(found.map(|(body, _)| body)),
        }
    }

    async fn put(&self, key: &str, value: Vec<u8>, ttl: Duration) -> CacheResult<()> {
        let expires = now_ms().saturating_add((ttl.as_millis() as u64).max(1));
        self.store.put(&self.object(key)?, value, Some(expires)).await
    }

    async fn delete(&self, key: &str) -> CacheResult<bool> {
        self.store.delete(&self.object(key)?).await
    }

    async fn delete_prefix(&self, prefix: &str) -> CacheResult<u64> {
        if !valid_prefix(prefix) {
            return Err(CacheError(format!("{} cache: not a cache namespace", self.name)));
        }
        let mut names = vec![];
        if prefix.is_empty() {
            names.extend(self.store.list(&format!("{}/", self.prefix)).await?.into_iter().map(|l| l.name));
        } else {
            for under in [format!("{}/{prefix}/", self.prefix), format!("{}/{prefix}.", self.prefix)] {
                names.extend(self.store.list(&under).await?.into_iter().map(|l| l.name));
            }
        }
        self.remove_all(names).await
    }

    async fn ping(&self) -> CacheResult<()> {
        self.store.ping().await
    }

    async fn maintain(&self) -> CacheResult<()> {
        {
            let mut last = self.last_maintained.lock().unwrap();
            if last.is_some_and(|at| at.elapsed() < MAINTAIN_EVERY) {
                return Ok(());
            }
            *last = Some(Instant::now());
        }
        let now = now_ms();
        let (expired, mut kept): (Vec<Listed>, Vec<Listed>) =
            self.store.list(&format!("{}/", self.prefix)).await?.into_iter().partition(|l| self.expired(l, now));
        let mut going: Vec<String> = expired.into_iter().map(|l| l.name).collect();
        let mut total: u64 = kept.iter().map(|l| l.size).sum();
        kept.sort_by_key(|l| l.modified_ms);
        for oldest in kept {
            if total <= self.max_bytes {
                break;
            }
            total -= oldest.size;
            going.push(oldest.name);
        }
        self.remove_all(going).await?;
        Ok(())
    }
}

/// The text of each `<tag>…</tag>` in turn, in a listing from a store. The listings are simple and
/// fixed in form, and the names in them are cache keys, so this is enough without an XML parser.
pub(crate) fn elements<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut found = vec![];
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(&close) else { break };
        found.push(&after[..end]);
        rest = &after[end + close.len()..];
    }
    found
}

pub(crate) fn element<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    elements(xml, tag).into_iter().next()
}

/// XML's escapes, undone.
pub(crate) fn unescape(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// A store's failure, by status alone: its error bodies and URLs can carry a signature or a token.
/// Writes whole objects that are kept until removed, for what is not a cache, such as log exports.
#[async_trait]
pub trait ObjectWriter: Send + Sync {
    /// `name` goes after the target's prefix.
    async fn write(&self, name: &str, body: Vec<u8>) -> CacheResult<()>;
    /// Whether the bucket or container can be reached with these credentials.
    async fn ping(&self) -> CacheResult<()>;
}

pub(crate) struct Writer<S> {
    pub(crate) store: S,
    pub(crate) prefix: String,
}

#[async_trait]
impl<S: ObjectStore> ObjectWriter for Writer<S> {
    async fn write(&self, name: &str, body: Vec<u8>) -> CacheResult<()> {
        let name = name.trim_start_matches('/');
        let full = if self.prefix.is_empty() { name.to_string() } else { format!("{}/{name}", self.prefix) };
        self.store.put(&full, body, None).await
    }

    async fn ping(&self) -> CacheResult<()> {
        self.store.ping().await
    }
}

pub(crate) fn status_failure(name: &str, what: &str, status: reqwest::StatusCode) -> CacheError {
    CacheError(format!("{name}: {what} failed with status {}", status.as_u16()))
}

pub(crate) fn request_failure(name: &str, what: &str, e: reqwest::Error) -> CacheError {
    let kind = if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "could not connect"
    } else {
        "failed"
    };
    CacheError(format!("{name}: {what} {kind}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listings_are_read_element_by_element() {
        let xml = "<List><Blob><Name>a/b&amp;c</Name></Blob><Blob><Name>d</Name></Blob><Next/></List>";
        let names: Vec<String> = elements(xml, "Name").into_iter().map(unescape).collect();
        assert_eq!(names, ["a/b&c", "d"]);
        assert_eq!(element(xml, "Missing"), None);
        assert_eq!(elements("<Name>unclosed", "Name"), Vec::<&str>::new());
    }

    #[test]
    fn expiry_is_by_metadata_or_else_by_age() {
        struct Nothing;
        #[async_trait]
        impl ObjectStore for Nothing {
            async fn get(&self, _: &str) -> CacheResult<Option<(Vec<u8>, Option<u64>)>> {
                Ok(None)
            }
            async fn put(&self, _: &str, _: Vec<u8>, _: Option<u64>) -> CacheResult<()> {
                Ok(())
            }
            async fn delete(&self, _: &str) -> CacheResult<bool> {
                Ok(false)
            }
            async fn list(&self, _: &str) -> CacheResult<Vec<Listed>> {
                Ok(vec![])
            }
            async fn ping(&self) -> CacheResult<()> {
                Ok(())
            }
        }
        let cache = ObjectCache::new(Nothing, "test", "", 0, Duration::from_secs(10));
        assert_eq!(cache.prefix, DEFAULT_PREFIX);
        let listed = |expires_ms, modified_ms| Listed { name: String::new(), size: 0, modified_ms, expires_ms };
        assert!(cache.expired(&listed(Some(100), 0), 100));
        assert!(!cache.expired(&listed(Some(101), 0), 100));
        assert!(cache.expired(&listed(None, 1_000), 11_000), "as old as anything can live");
        assert!(!cache.expired(&listed(None, 1_001), 11_000));
        assert!(cache.object("../x").is_err());
    }
}

#[cfg(test)]
mod housekeeping_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Default)]
    struct Counting(AtomicUsize);

    #[async_trait]
    impl ObjectStore for Counting {
        async fn get(&self, _: &str) -> CacheResult<Option<(Vec<u8>, Option<u64>)>> {
            Ok(None)
        }
        async fn put(&self, _: &str, _: Vec<u8>, _: Option<u64>) -> CacheResult<()> {
            Ok(())
        }
        async fn delete(&self, _: &str) -> CacheResult<bool> {
            Ok(false)
        }
        async fn list(&self, _: &str) -> CacheResult<Vec<Listed>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(vec![])
        }
        async fn ping(&self) -> CacheResult<()> {
            Ok(())
        }
    }

    /// Listing a whole store is not something to do every minute.
    #[tokio::test]
    async fn housekeeping_runs_at_most_every_ten_minutes() {
        let cache = ObjectCache::new(Counting::default(), "test", "p", 1, Duration::from_secs(10));
        cache.maintain().await.unwrap();
        cache.maintain().await.unwrap();
        assert_eq!(cache.store.0.load(Ordering::SeqCst), 1);
        *cache.last_maintained.lock().unwrap() = Some(Instant::now() - MAINTAIN_EVERY);
        cache.maintain().await.unwrap();
        assert_eq!(cache.store.0.load(Ordering::SeqCst), 2);
    }
}
