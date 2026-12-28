//! Resolved keys shared between instances through Redis (`auth.key_cache_redis`).
//!
//! Each entry carries the epoch it was read under, and any committed management change bumps the
//! epoch, so one `INCR` retires every entry on every instance. Reading the epoch and the entry takes
//! one round trip. The epoch is read before the database, so a lookup racing a change stores its
//! result under the old epoch, where nobody will use it. Entries are encrypted with a key derived
//! from the pepper: whoever can write to Redis must not be able to mint an identity, and a key's
//! limits are not Redis's business. If Redis is slow or down, the database answers.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use lv_store::KeyAuthRow;
use redis::{AsyncCommands, aio::ConnectionManager};
use serde::{Deserialize, Serialize};

use crate::{AppState, seal};

const TIMEOUT: Duration = Duration::from_millis(100);

/// How long an instance skips Redis after a change it has seen: long enough for the epoch to be
/// bumped, so it cannot read back what it just invalidated.
const PAUSE: Duration = Duration::from_secs(2);

pub(crate) struct SharedCache {
    connection: ConnectionManager,
    namespace: String,
    pepper: Vec<u8>,
    ttl: Duration,
    paused_until: Mutex<Option<Instant>>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    epoch: u64,
    row: KeyAuthRow,
}

/// The outcome of a lookup: the row if there was a usable entry, and the epoch to store under.
#[derive(Default)]
pub(crate) struct Shared {
    pub(crate) row: Option<KeyAuthRow>,
    pub(crate) epoch: Option<u64>,
}

impl SharedCache {
    pub(crate) async fn connect(
        url: &str,
        namespace: &str,
        pepper: Vec<u8>,
        ttl: Duration,
    ) -> Result<Arc<Self>, String> {
        let connection = lv_router::redis_connection(url).await?;
        Ok(Arc::new(Self { connection, namespace: namespace.to_string(), pepper, ttl, paused_until: Mutex::new(None) }))
    }

    fn epoch_key(&self) -> String {
        format!("{}:auth:epoch", self.namespace)
    }

    fn entry_key(&self, hash: &[u8]) -> String {
        format!("{}:auth:key:{}", self.namespace, hex::encode(hash))
    }

    fn context(hash: &[u8]) -> String {
        format!("auth-cache:{}", hex::encode(hash))
    }

    fn paused(&self) -> bool {
        self.paused_until.lock().unwrap().is_some_and(|until| until > Instant::now())
    }

    /// Retires every shared entry, here at once and elsewhere as soon as Redis has the new epoch.
    pub(crate) fn invalidate(&self) {
        *self.paused_until.lock().unwrap() = Some(Instant::now() + PAUSE);
        let (Ok(runtime), mut connection, key) =
            (tokio::runtime::Handle::try_current(), self.connection.clone(), self.epoch_key())
        else {
            return;
        };
        runtime.spawn(async move {
            let bumped: redis::RedisResult<u64> = connection.incr(&key, 1).await;
            if let Err(e) = bumped {
                tracing::warn!(error = %e, "cannot retire shared key cache entries; they expire with the cache TTL");
            }
        });
    }

    async fn read(&self, hash: &[u8]) -> Shared {
        if self.paused() {
            return Shared::default();
        }
        let mut connection = self.connection.clone();
        let keys = [self.epoch_key(), self.entry_key(hash)];
        let found = tokio::time::timeout(TIMEOUT, async {
            redis::cmd("MGET").arg(&keys).query_async::<(Option<u64>, Option<Vec<u8>>)>(&mut connection).await
        })
        .await;
        let (epoch, sealed) = match found {
            Ok(Ok(values)) => values,
            Ok(Err(e)) => {
                tracing::debug!(error = %e, "shared key cache unavailable");
                return Shared::default();
            }
            Err(_) => return Shared::default(),
        };
        let epoch = epoch.unwrap_or(0);
        let entry = sealed
            .and_then(|data| seal::open(&self.pepper, &Self::context(hash), &data))
            .and_then(|plain| serde_json::from_slice::<Entry>(&plain).ok())
            .filter(|entry| entry.epoch == epoch);
        let row =
            entry.map(|entry| entry.row).filter(|row| row.grace_until.is_none_or(|until| until > chrono::Utc::now()));
        Shared { row, epoch: Some(epoch) }
    }

    fn write(self: &Arc<Self>, hash: &[u8], row: &KeyAuthRow, epoch: u64) {
        if self.paused() {
            return;
        }
        let entry = Entry { epoch, row: row.clone() };
        let Some(sealed) =
            serde_json::to_vec(&entry).ok().and_then(|plain| seal::seal(&self.pepper, &Self::context(hash), &plain))
        else {
            return;
        };
        let (mut connection, key, ttl) = (self.connection.clone(), self.entry_key(hash), self.ttl);
        tokio::spawn(async move {
            let options = redis::SetOptions::default()
                .with_expiration(redis::SetExpiry::PX(ttl.as_millis().try_into().unwrap_or(u64::MAX)));
            let stored: redis::RedisResult<()> = connection.set_options(&key, sealed, options).await;
            if let Err(e) = stored {
                tracing::debug!(error = %e, "cannot write to the shared key cache");
            }
        });
    }
}

pub(crate) async fn lookup(state: &AppState, hash: &[u8]) -> Shared {
    match state.auth_cache.shared() {
        Some(cache) => cache.read(hash).await,
        None => Shared::default(),
    }
}

pub(crate) fn store(state: &AppState, hash: &[u8], row: &KeyAuthRow, epoch: Option<u64>) {
    if let (Some(cache), Some(epoch)) = (state.auth_cache.shared(), epoch) {
        cache.write(hash, row, epoch);
    }
}
