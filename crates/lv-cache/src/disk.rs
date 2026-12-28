//! In files, one to an entry, under a directory per namespace.
//!
//! A file starts with the second it expires, and appears whole, by renaming, or not at all. Nothing
//! removes a file by itself, so [`CacheBackend::maintain`] clears what has expired and then, past
//! the size limit, what was written longest ago.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;

use crate::{CacheBackend, CacheError, CacheResult, key::under_prefix, valid_key};

const HEADER: usize = 8;

/// A file being written is left alone for this long, in case it is simply not finished.
const ABANDONED_AFTER: Duration = Duration::from_secs(600);

pub struct DiskCache {
    root: PathBuf,
    max_bytes: u64,
    writes: AtomicU64,
}

fn failed(e: std::io::Error) -> CacheError {
    CacheError(format!("disk cache: {}", e.kind()))
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl DiskCache {
    pub fn new(root: impl Into<PathBuf>, max_bytes: u64) -> Self {
        Self { root: root.into(), max_bytes, writes: AtomicU64::new(0) }
    }

    fn path(&self, key: &str) -> CacheResult<PathBuf> {
        if !valid_key(key) {
            return Err(CacheError("not a cache key".into()));
        }
        Ok(self.root.join(key))
    }

    fn write_private() -> std::fs::OpenOptions {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
    }
}

type Found = (PathBuf, u64, Option<u64>, SystemTime);

/// Every entry: where, how big, when it expires, when it was written.
fn walk(root: &Path) -> std::io::Result<Vec<Found>> {
    use std::io::Read;
    let mut found = vec![];
    let namespaces = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(e),
    };
    for namespace in namespaces.flatten() {
        let Ok(files) = std::fs::read_dir(namespace.path()) else {
            continue;
        };
        for file in files.flatten() {
            let Ok(meta) = file.metadata() else {
                continue;
            };
            let written = meta.modified().unwrap_or(UNIX_EPOCH);
            // A file being written has no expiry yet, and has a name no entry can have.
            if file.file_name().to_string_lossy().starts_with('.') {
                let stale = written.elapsed().is_ok_and(|age| age > ABANDONED_AFTER);
                found.push((file.path(), meta.len(), stale.then_some(0), written));
                continue;
            }
            let mut header = [0; HEADER];
            let expires = std::fs::File::open(file.path())
                .and_then(|mut f| f.read_exact(&mut header))
                .ok()
                .map(|()| u64::from_le_bytes(header));
            found.push((file.path(), meta.len(), Some(expires.unwrap_or(0)), written));
        }
    }
    Ok(found)
}

fn maintain(root: &Path, max_bytes: u64) -> std::io::Result<()> {
    let now = now_ms();
    let mut kept = vec![];
    for (path, size, expires, written) in walk(root)? {
        if expires.is_some_and(|at| at <= now) {
            let _ = std::fs::remove_file(path);
        } else {
            kept.push((path, size, written));
        }
    }
    let mut total: u64 = kept.iter().map(|(_, size, _)| size).sum();
    kept.sort_by_key(|(_, _, written)| *written);
    for (path, size, _) in kept {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= size;
        }
    }
    Ok(())
}

#[async_trait]
impl CacheBackend for DiskCache {
    fn name(&self) -> &'static str {
        "disk"
    }

    async fn get(&self, key: &str) -> CacheResult<Option<Vec<u8>>> {
        let path = self.path(key)?;
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(failed(e)),
        };
        let Some(header) = bytes.get(..HEADER) else {
            return Ok(None);
        };
        let expires = u64::from_le_bytes(header.try_into().unwrap_or_default());
        if expires <= now_ms() {
            let _ = tokio::fs::remove_file(&path).await;
            return Ok(None);
        }
        Ok(Some(bytes[HEADER..].to_vec()))
    }

    async fn put(&self, key: &str, value: Vec<u8>, ttl: Duration) -> CacheResult<()> {
        use std::io::Write;
        let path = self.path(key)?;
        let write = self.writes.fetch_add(1, Ordering::Relaxed);
        let expires = now_ms().saturating_add(ttl.as_millis() as u64);
        tokio::task::spawn_blocking(move || {
            let directory = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
            std::fs::create_dir_all(directory)?;
            let temporary = directory.join(format!(".{}-{write}", std::process::id()));
            let mut file = DiskCache::write_private().open(&temporary)?;
            let wrote = file
                .write_all(&expires.to_le_bytes())
                .and_then(|()| file.write_all(&value))
                .and_then(|()| std::fs::rename(&temporary, &path));
            if wrote.is_err() {
                let _ = std::fs::remove_file(&temporary);
            }
            wrote
        })
        .await
        .map_err(|e| CacheError(e.to_string()))?
        .map_err(failed)
    }

    async fn delete(&self, key: &str) -> CacheResult<bool> {
        match tokio::fs::remove_file(self.path(key)?).await {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(failed(e)),
        }
    }

    async fn delete_prefix(&self, prefix: &str) -> CacheResult<u64> {
        if !crate::valid_prefix(prefix) {
            return Err(CacheError("not a cache namespace".into()));
        }
        let (root, prefix) = (self.root.clone(), prefix.to_string());
        tokio::task::spawn_blocking(move || {
            let mut removed = 0;
            let namespaces = match std::fs::read_dir(&root) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
                Err(e) => return Err(e),
            };
            for namespace in namespaces.flatten() {
                if !under_prefix(&namespace.file_name().to_string_lossy(), &prefix) {
                    continue;
                }
                let Ok(files) = std::fs::read_dir(namespace.path()) else {
                    continue;
                };
                for file in files.flatten() {
                    if std::fs::remove_file(file.path()).is_ok() && !file.file_name().to_string_lossy().starts_with('.')
                    {
                        removed += 1;
                    }
                }
            }
            Ok(removed)
        })
        .await
        .map_err(|e| CacheError(e.to_string()))?
        .map_err(failed)
    }

    async fn ping(&self) -> CacheResult<()> {
        tokio::fs::create_dir_all(&self.root).await.map_err(failed)
    }

    async fn maintain(&self) -> CacheResult<()> {
        let (root, max_bytes) = (self.root.clone(), self.max_bytes);
        tokio::task::spawn_blocking(move || maintain(&root, max_bytes))
            .await
            .map_err(|e| CacheError(e.to_string()))?
            .map_err(failed)
    }
}
