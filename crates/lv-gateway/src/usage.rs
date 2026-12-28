//! The usage pipeline (ARCHITECTURE.md §9.1, ADR-006).
//!
//! A finished request emits an event without waiting. A shipper puts events in a Redis stream, or
//! with no Redis hands them straight to the writer. If that fails they go to a local log (a "WAL")
//! and are sent again once things recover. Writers read the stream as a consumer group, commit a batch
//! to PostgreSQL, then acknowledge it. An event may therefore be delivered more than once, and the
//! store counts it once. A writer that dies leaves its batch pending, and another takes it over.

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use lv_config::UsageConfig;
use lv_store::{Store, UsageEvent};
use redis::{
    AsyncCommands, RedisResult,
    aio::ConnectionManager,
    streams::{StreamClaimReply, StreamId, StreamPendingCountReply, StreamReadOptions, StreamReadReply},
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

const CHANNEL_CAPACITY: usize = 65_536;
const GROUP: &str = "writers";
const STREAM_MAX_LEN: usize = 1_000_000;
const WAL_REPLAY_EVERY: Duration = Duration::from_secs(10);
const REDIS_TIMEOUT: Duration = Duration::from_secs(2);
/// How long to go straight to the database after Redis fails, before trying it again.
const REDIS_AWAY: Duration = Duration::from_secs(5);

enum Message {
    Event(Box<UsageEvent>),
    Flush(oneshot::Sender<()>),
}

/// Makes the coming days' log partitions and removes what is past its time. Every instance runs this:
/// each step does nothing if another has just done it.
pub(crate) async fn apply_retention(store: &Store, config: &UsageConfig) {
    match store.maintain_log_partitions(3, config.log_retention_days).await {
        Ok(dropped) if dropped > 0 => tracing::info!(dropped, "dropped request logs past retention"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "cannot maintain request log partitions"),
    }
    if let Some(days) = config.body_retention_days {
        match store.clear_old_bodies(days).await {
            Ok(cleared) if cleared > 0 => tracing::info!(cleared, "cleared stored bodies past retention"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "cannot clear stored bodies past retention"),
        }
    }
    if let Some(days) = config.daily_retention_days {
        match store.drop_old_daily_totals(days).await {
            Ok(removed) if removed > 0 => tracing::info!(removed, "removed daily totals past retention"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "cannot remove daily totals past retention"),
        }
    }
}

/// See [`UsagePipeline::stats`].
#[derive(Debug, Clone, Copy)]
pub struct UsageStats {
    pub emitted: u64,
    pub written: u64,
    pub kept_on_disk: u64,
    pub lost: u64,
    pub queued: usize,
    pub waiting_files: usize,
}

/// The sending side, held by the gateway.
pub struct UsagePipeline {
    sender: mpsc::Sender<Message>,
    receiver: std::sync::Mutex<Option<mpsc::Receiver<Message>>>,
    wal: Arc<Wal>,
    config: UsageConfig,
    store: Store,
    redis_url: Option<String>,
    stream_key: String,
    /// Events that could not be kept at all: logged as errors as they happen, and should stay zero.
    lost: AtomicU64,
    emitted: AtomicU64,
    written: AtomicU64,
    kept_on_disk: AtomicU64,
    redis_away_until: std::sync::Mutex<Option<tokio::time::Instant>>,
    /// Hears of each event once it is on the record, for sending it on.
    exports: Option<Arc<lv_observability::ExportHub>>,
}

impl UsagePipeline {
    pub fn new(
        store: Store,
        config: UsageConfig,
        redis: Option<(&str, &str)>,
        exports: Option<Arc<lv_observability::ExportHub>>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(CHANNEL_CAPACITY);
        let wal = Arc::new(Wal::new(PathBuf::from(&config.wal_dir)));
        Self {
            sender,
            receiver: std::sync::Mutex::new(Some(receiver)),
            wal,
            config,
            store,
            redis_url: redis.map(|(url, _)| url.to_string()),
            stream_key: redis.map(|(_, namespace)| format!("{namespace}:usage")).unwrap_or_default(),
            lost: AtomicU64::new(0),
            emitted: AtomicU64::new(0),
            written: AtomicU64::new(0),
            kept_on_disk: AtomicU64::new(0),
            redis_away_until: std::sync::Mutex::default(),
            exports,
        }
    }

    /// Hands over an event without waiting. If the queue is full the event goes straight to the local
    /// log, so a traffic spike slows nothing and loses nothing.
    pub fn emit(&self, event: UsageEvent) {
        self.emitted.fetch_add(1, Ordering::Relaxed);
        match self.sender.try_send(Message::Event(Box::new(event))) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(Message::Event(event)))
            | Err(mpsc::error::TrySendError::Closed(Message::Event(event))) => {
                match self.wal.append(std::slice::from_ref(&*event)) {
                    Ok(()) => {
                        self.kept_on_disk.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        self.lost.fetch_add(1, Ordering::Relaxed);
                        tracing::error!(error = %e, request_id = %event.request_id, "lost a usage event");
                    }
                }
            }
            Err(_) => {}
        }
    }

    /// How far events have got, for metrics. `written` counts those this process wrote to the database,
    /// including those another process emitted.
    pub fn stats(&self) -> UsageStats {
        UsageStats {
            emitted: self.emitted.load(Ordering::Relaxed),
            written: self.written.load(Ordering::Relaxed),
            kept_on_disk: self.kept_on_disk.load(Ordering::Relaxed),
            lost: self.lost.load(Ordering::Relaxed),
            queued: self.sender.max_capacity() - self.sender.capacity(),
            waiting_files: self.wal.file_count(),
        }
    }

    /// Waits until everything emitted so far has been shipped, as on shutdown.
    pub async fn flush(&self) {
        let (done, wait) = oneshot::channel();
        if self.sender.send(Message::Flush(done)).await.is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(10), wait).await;
        }
    }

    #[cfg(test)]
    fn lost_events(&self) -> u64 {
        self.lost.load(Ordering::Relaxed)
    }

    /// Starts the shipper and writers. Called once.
    pub fn start(self: &Arc<Self>) {
        let Some(receiver) = self.receiver.lock().unwrap().take() else {
            return;
        };
        tokio::spawn(self.clone().ship_loop(receiver));
        if self.redis_url.is_some() {
            tokio::spawn(self.clone().writer_loop());
        }
        let store = self.store.clone();
        let config = self.config.clone();
        tokio::spawn(async move {
            loop {
                apply_retention(&store, &config).await;
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        });
    }

    async fn connect(&self) -> Option<ConnectionManager> {
        let url = self.redis_url.as_deref()?;
        match tokio::time::timeout(REDIS_TIMEOUT, lv_router::redis_connection_waiting(url, Duration::from_secs(5)))
            .await
        {
            Ok(Ok(connection)) => Some(connection),
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "cannot reach Redis for usage events");
                None
            }
            Err(_) => {
                tracing::warn!("timed out reaching Redis for usage events");
                None
            }
        }
    }

    /// Sends a batch on its way: to the stream, or to the database if there is no Redis or Redis is
    /// away. Recording is idempotent, so taking either way, or both, counts an event once.
    async fn ship(&self, connection: &mut Option<ConnectionManager>, batch: &[UsageEvent]) -> Result<(), String> {
        if self.redis_url.is_some() {
            let away = self.redis_away_until.lock().unwrap().is_some_and(|until| tokio::time::Instant::now() < until);
            if !away {
                match self.ship_to_stream(connection, batch).await {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        tracing::warn!(error = %e, "cannot reach Redis for usage events; writing them directly");
                        *self.redis_away_until.lock().unwrap() = Some(tokio::time::Instant::now() + REDIS_AWAY);
                    }
                }
            }
        }
        self.record(batch).await
    }

    /// Puts events on the record, then hands those that were new to the exports, so that each is
    /// exported once however often it is delivered here.
    async fn record(&self, events: &[UsageEvent]) -> Result<(), String> {
        let new = self.store.record_usage_new(events).await.map_err(|e| e.to_string())?;
        self.written.fetch_add(events.len() as u64, Ordering::Relaxed);
        if let Some(exports) = &self.exports
            && !new.is_empty()
        {
            let new: Vec<UsageEvent> = new.into_iter().map(|i| events[i].clone()).collect();
            exports.accept(&new).await;
        }
        Ok(())
    }

    async fn ship_to_stream(
        &self,
        connection: &mut Option<ConnectionManager>,
        batch: &[UsageEvent],
    ) -> Result<(), String> {
        if connection.is_none() {
            *connection = self.connect().await;
        }
        let Some(redis) = connection.as_mut() else {
            return Err("Redis is unreachable".into());
        };
        let mut pipe = redis::pipe();
        for event in batch {
            let body = serde_json::to_string(event).map_err(|e| e.to_string())?;
            pipe.cmd("XADD")
                .arg(&self.stream_key)
                .arg("MAXLEN")
                .arg("~")
                .arg(STREAM_MAX_LEN)
                .arg("*")
                .arg("e")
                .arg(body)
                .ignore();
        }
        let sent = tokio::time::timeout(REDIS_TIMEOUT, pipe.query_async::<()>(redis)).await;
        match sent {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                *connection = None;
                Err(e.to_string())
            }
            Err(_) => {
                *connection = None;
                Err("timed out writing to Redis".into())
            }
        }
    }

    /// Ships a batch, or keeps it in the local log for later.
    async fn ship_or_keep(&self, connection: &mut Option<ConnectionManager>, batch: &[UsageEvent]) -> bool {
        match self.ship(connection, batch).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(error = %e, events = batch.len(), "keeping usage events locally until this recovers");
                match self.wal.append(batch) {
                    Ok(()) => {
                        self.kept_on_disk.fetch_add(batch.len() as u64, Ordering::Relaxed);
                    }
                    Err(e) => {
                        self.lost.fetch_add(batch.len() as u64, Ordering::Relaxed);
                        tracing::error!(error = %e, events = batch.len(), "lost usage events");
                    }
                }
                false
            }
        }
    }

    async fn ship_loop(self: Arc<Self>, mut receiver: mpsc::Receiver<Message>) {
        let mut connection = None;
        let flush_every = Duration::from_millis(self.config.flush_ms);
        let mut replay = tokio::time::interval(WAL_REPLAY_EVERY);
        replay.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut batch: Vec<UsageEvent> = Vec::new();
        let mut waiting: Vec<oneshot::Sender<()>> = Vec::new();
        let mut healthy = true;
        loop {
            tokio::select! {
                message = receiver.recv() => match message {
                    Some(Message::Event(event)) => batch.push(*event),
                    Some(Message::Flush(done)) => waiting.push(done),
                    None => {
                        self.ship_or_keep(&mut connection, &batch).await;
                        return;
                    }
                },
                _ = tokio::time::sleep(flush_every), if !batch.is_empty() => {
                    healthy = self.ship_or_keep(&mut connection, &batch).await;
                    batch.clear();
                }
                _ = replay.tick() => {
                    if healthy || self.wal.has_files() {
                        healthy = self.replay_wal(&mut connection).await;
                    }
                }
            }
            if batch.len() >= self.config.batch_size || (!waiting.is_empty() && !batch.is_empty()) {
                healthy = self.ship_or_keep(&mut connection, &batch).await;
                batch.clear();
            }
            if batch.is_empty() {
                for done in waiting.drain(..) {
                    let _ = done.send(());
                }
            }
        }
    }

    /// Sends kept events again. Answers whether the way out is working.
    async fn replay_wal(&self, connection: &mut Option<ConnectionManager>) -> bool {
        for path in self.wal.claim_files() {
            let events = match Wal::read(&path) {
                Ok(events) => events,
                Err(e) => {
                    tracing::warn!(error = %e, path = %path.display(), "cannot read kept usage events");
                    continue;
                }
            };
            for chunk in events.chunks(self.config.batch_size.max(1)) {
                if let Err(e) = self.ship(connection, chunk).await {
                    tracing::debug!(error = %e, "still cannot send kept usage events");
                    return false;
                }
            }
            tracing::info!(events = events.len(), "sent usage events kept during an outage");
            if let Err(e) = std::fs::remove_file(&path) {
                // Sent, and will be sent again next time; the store counts them once.
                tracing::warn!(error = %e, path = %path.display(), "cannot remove kept usage events");
            }
        }
        true
    }

    // -----------------------------------------------------------------------------------------
    // The consumer group
    // -----------------------------------------------------------------------------------------

    async fn writer_loop(self: Arc<Self>) {
        let consumer = Uuid::new_v4().to_string();
        let mut last_claim = tokio::time::Instant::now();
        loop {
            let Some(mut redis) = self.connect().await else {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            let created: RedisResult<()> = redis.xgroup_create_mkstream(&self.stream_key, GROUP, "0").await;
            if let Err(e) = created
                && e.code() != Some("BUSYGROUP")
            {
                tracing::warn!(error = %e, "cannot create the usage consumer group");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            loop {
                if last_claim.elapsed() >= Duration::from_secs(self.config.claim_after_secs.max(1)) {
                    last_claim = tokio::time::Instant::now();
                    if let Err(e) = self.take_over_abandoned(&mut redis, &consumer).await {
                        tracing::warn!(error = %e, "cannot take over abandoned usage events");
                    }
                }
                let options =
                    StreamReadOptions::default().group(GROUP, &consumer).count(self.config.batch_size).block(500);
                let read: RedisResult<StreamReadReply> =
                    redis.xread_options(&[&self.stream_key], &[">"], &options).await;
                match read {
                    Ok(reply) => {
                        let entries: Vec<StreamId> = reply.keys.into_iter().flat_map(|k| k.ids).collect();
                        if let Err(e) = self.commit_entries(&mut redis, entries).await {
                            // Left pending, for this writer or another to take over.
                            tracing::warn!(error = %e, "cannot write usage events yet");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "lost the usage stream; reconnecting");
                        break;
                    }
                }
            }
        }
    }

    /// Commits to the database, then acknowledges. A crash between the two delivers the batch again,
    /// and the store counts it once.
    async fn commit_entries(&self, redis: &mut ConnectionManager, entries: Vec<StreamId>) -> Result<(), String> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut events = Vec::with_capacity(entries.len());
        for entry in &entries {
            let body: Option<String> = entry.get("e");
            match body.as_deref().map(serde_json::from_str::<UsageEvent>) {
                Some(Ok(event)) => events.push(event),
                // Unreadable forever, so holding it pending would only retry it forever.
                _ => tracing::error!(id = %entry.id, "dropping an unreadable usage event"),
            }
        }
        self.record(&events).await?;
        let ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        let _: i64 = redis.xack(&self.stream_key, GROUP, &ids).await.map_err(|e| e.to_string())?;
        let _: i64 = redis.xdel(&self.stream_key, &ids).await.map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Takes over what other writers read but never acknowledged, and also this writer's own batches
    /// that could not be committed.
    async fn take_over_abandoned(&self, redis: &mut ConnectionManager, consumer: &str) -> Result<(), String> {
        let idle = self.config.claim_after_secs.saturating_mul(1000) as usize;
        let pending: StreamPendingCountReply = redis
            .xpending_count(&self.stream_key, GROUP, "-", "+", self.config.batch_size)
            .await
            .map_err(|e| e.to_string())?;
        let ids: Vec<String> = pending.ids.into_iter().filter(|p| p.last_delivered_ms >= idle).map(|p| p.id).collect();
        if ids.is_empty() {
            return Ok(());
        }
        let claimed: StreamClaimReply =
            redis.xclaim(&self.stream_key, GROUP, consumer, idle, &ids).await.map_err(|e| e.to_string())?;
        tracing::info!(events = claimed.ids.len(), "took over abandoned usage events");
        self.commit_entries(redis, claimed.ids).await
    }
}

// ---------------------------------------------------------------------------------------------
// The local log
// ---------------------------------------------------------------------------------------------

/// Events kept on this machine's disk while the way out is down. One JSON event per line, synced after
/// each batch. Files are renamed before being sent, so instances sharing a directory do not fight, and
/// a crash mid-send only repeats events, which the store counts once.
struct Wal {
    dir: PathBuf,
    /// The file this process appends to.
    current: std::sync::Mutex<Option<std::fs::File>>,
    path: PathBuf,
}

const CLAIM_SUFFIX: &str = ".sending";

impl Wal {
    fn new(dir: PathBuf) -> Self {
        let path = dir.join(format!("usage-{}.wal", Uuid::new_v4().simple()));
        Self { dir, current: std::sync::Mutex::new(None), path }
    }

    fn append(&self, events: &[UsageEvent]) -> std::io::Result<()> {
        let mut text = String::new();
        for event in events {
            text.push_str(&serde_json::to_string(event)?);
            text.push('\n');
        }
        let mut current = self.current.lock().unwrap();
        if current.is_none() {
            std::fs::create_dir_all(&self.dir)?;
            *current = Some(std::fs::OpenOptions::new().create(true).append(true).open(&self.path)?);
        }
        let file = current.as_mut().expect("just opened");
        file.write_all(text.as_bytes())?;
        file.sync_data()
    }

    fn entries(&self) -> Vec<PathBuf> {
        let Ok(read) = std::fs::read_dir(&self.dir) else {
            return vec![];
        };
        read.filter_map(Result::ok).map(|e| e.path()).filter(|p| Self::is_ours(p)).collect()
    }

    fn is_ours(path: &Path) -> bool {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("usage-") && (n.ends_with(".wal") || n.ends_with(CLAIM_SUFFIX)))
    }

    fn has_files(&self) -> bool {
        !self.entries().is_empty()
    }

    fn file_count(&self) -> usize {
        self.entries().len()
    }

    /// Everything waiting to be sent. The file being appended to is closed first, so later events
    /// start a new one.
    fn claim_files(&self) -> Vec<PathBuf> {
        {
            let mut current = self.current.lock().unwrap();
            *current = None;
        }
        let mut out = vec![];
        for path in self.entries() {
            if path.extension().and_then(|e| e.to_str()) == Some("sending") {
                // From a crashed run, or an instance now sending it. Repeating is harmless.
                out.push(path);
                continue;
            }
            let claimed = PathBuf::from(format!("{}{CLAIM_SUFFIX}", path.display()));
            if std::fs::rename(&path, &claimed).is_ok() {
                out.push(claimed);
            }
        }
        out
    }

    /// A line torn by a crash is skipped: everything before it was synced whole.
    fn read(path: &Path) -> std::io::Result<Vec<UsageEvent>> {
        let text = std::fs::read_to_string(path)?;
        Ok(text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect())
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use lv_store::testing::TestDb;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    use super::*;

    fn event(cost: &str) -> UsageEvent {
        UsageEvent {
            request_id: Uuid::now_v7(),
            started_at: Utc::now(),
            ended_at: Utc::now(),
            call_type: "chat".into(),
            status: "success".into(),
            http_status: 200,
            model_group: Some("gpt".into()),
            provider: Some("openai".into()),
            deployment_id: Some("d".into()),
            prompt_tokens: 10,
            completion_tokens: 5,
            cost: Some(Decimal::from_str(cost).unwrap()),
            tags: vec!["t".into()],
            ..Default::default()
        }
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lv-usage-test-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn config(dir: &Path) -> UsageConfig {
        UsageConfig {
            wal_dir: dir.display().to_string(),
            flush_ms: 20,
            batch_size: 100,
            claim_after_secs: 1,
            log_retention_days: 90,
            ..Default::default()
        }
    }

    async fn as_system_scalar(store: &Store, sql: &str) -> Decimal {
        let mut tx = store.pool().begin().await.unwrap();
        sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
        let out: Decimal = sqlx::query_scalar(sql).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        out
    }

    async fn logged(store: &Store) -> Decimal {
        as_system_scalar(store, "SELECT count(*)::numeric FROM request_logs").await
    }

    async fn global_spend(store: &Store) -> Decimal {
        as_system_scalar(store, "SELECT coalesce(sum(spend), 0) FROM usage_daily WHERE dimension_type = 'global'").await
    }

    /// Waits for `count` logged events, checking every 25 ms up to `tries` times.
    async fn wait_within(store: &Store, count: i64, tries: usize) {
        for _ in 0..tries {
            if logged(store).await == Decimal::from(count) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("expected {count} logged events, have {}", logged(store).await);
    }

    #[tokio::test]
    async fn delivering_twice_counts_once() {
        let Some(db) = TestDb::new().await else {
            return;
        };
        let events = [event("0.1"), event("0.2")];
        assert_eq!(db.store.record_usage(&events).await.unwrap(), 2);
        assert_eq!(db.store.record_usage(&events).await.unwrap(), 0, "the same batch again");
        let mixed = [events[0].clone(), event("0.4"), events[1].clone()];
        assert_eq!(db.store.record_usage(&mixed).await.unwrap(), 1, "only the new one");
        let dup = event("0.8");
        assert_eq!(db.store.record_usage(&[dup.clone(), dup]).await.unwrap(), 1, "twice in one batch");
        assert_eq!(logged(&db.store).await, Decimal::from(4));
        assert_eq!(global_spend(&db.store).await, Decimal::from_str("1.5").unwrap());
    }

    /// Linux's clock reads nanoseconds and the database keeps microseconds: such events must still
    /// add to the totals and budgets, once each.
    #[tokio::test]
    async fn times_finer_than_the_database_keeps_still_count() {
        let Some(db) = TestDb::new().await else {
            return;
        };
        let mut fine = event("0.3");
        fine.started_at = chrono::TimeZone::timestamp_opt(&Utc, 1_798_000_000, 123_456_789).unwrap();
        fine.ended_at = fine.started_at + chrono::Duration::milliseconds(40);
        assert_eq!(db.store.record_usage(std::slice::from_ref(&fine)).await.unwrap(), 1);
        assert_eq!(db.store.record_usage(&[fine]).await.unwrap(), 0, "the same event again");
        assert_eq!(logged(&db.store).await, Decimal::from(1));
        assert_eq!(global_spend(&db.store).await, Decimal::from_str("0.3").unwrap());
    }

    #[tokio::test]
    async fn without_redis_events_go_straight_to_the_database() {
        let Some(db) = TestDb::new().await else {
            return;
        };
        let dir = scratch();
        let pipeline = Arc::new(UsagePipeline::new(db.store.clone(), config(&dir), None, None));
        pipeline.start();
        pipeline.emit(event("0.25"));
        pipeline.emit(event("0.25"));
        pipeline.flush().await;
        assert_eq!(logged(&db.store).await, Decimal::from(2));
        assert!(!pipeline.wal.has_files());
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn events_survive_an_outage_and_arrive_once() {
        let Some(db) = TestDb::new().await else {
            return;
        };
        let dir = scratch();
        // Neither Redis nor the database answering: everything is kept on disk.
        let closed = {
            let store = lv_store::Store::connect(&db.url, 1).await.unwrap().system();
            store.pool().close().await;
            store
        };
        let dead = Arc::new(UsagePipeline::new(closed, config(&dir), Some(("redis://127.0.0.1:1", "dead")), None));
        dead.start();
        let sent: Vec<UsageEvent> = (0..5).map(|_| event("0.1")).collect();
        for e in &sent {
            dead.emit(e.clone());
        }
        dead.flush().await;
        assert_eq!(logged(&db.store).await, Decimal::ZERO);
        assert!(dead.wal.has_files(), "kept locally");
        assert_eq!(dead.lost_events(), 0);

        // A later run, with the way out working, sends them, without having been told they were there.
        let recovered = UsagePipeline::new(db.store.clone(), config(&dir), None, None);
        let mut connection = None;
        assert!(recovered.replay_wal(&mut connection).await);
        assert_eq!(logged(&db.store).await, Decimal::from(5));
        assert_eq!(global_spend(&db.store).await, Decimal::from_str("0.5").unwrap());
        assert!(!recovered.wal.has_files(), "nothing left to send");

        // A crash after sending but before removing the file sends them again: still counted once.
        recovered.wal.append(&sent).unwrap();
        assert!(recovered.replay_wal(&mut connection).await);
        assert_eq!(logged(&db.store).await, Decimal::from(5));
        assert_eq!(global_spend(&db.store).await, Decimal::from_str("0.5").unwrap());
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn with_redis_away_events_go_straight_to_the_database() {
        let Some(db) = TestDb::new().await else {
            return;
        };
        let dir = scratch();
        let pipeline =
            Arc::new(UsagePipeline::new(db.store.clone(), config(&dir), Some(("redis://127.0.0.1:1", "dead")), None));
        pipeline.start();
        for _ in 0..5 {
            pipeline.emit(event("0.1"));
        }
        pipeline.flush().await;
        assert_eq!(logged(&db.store).await, Decimal::from(5), "on the record, not waiting for Redis");
        assert!(!pipeline.wal.has_files(), "with no need to keep them");
        assert_eq!(pipeline.lost_events(), 0);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_database_outage_keeps_events_too() {
        let Some(db) = TestDb::new().await else {
            return;
        };
        let dir = scratch();
        let closed = {
            let store = lv_store::Store::connect(&db.url, 1).await.unwrap().system();
            store.pool().close().await;
            store
        };
        let pipeline = UsagePipeline::new(closed, config(&dir), None, None);
        let batch = [event("0.3")];
        let mut connection = None;
        assert!(!pipeline.ship_or_keep(&mut connection, &batch).await);
        assert!(pipeline.wal.has_files());
        let recovered = UsagePipeline::new(db.store.clone(), config(&dir), None, None);
        assert!(recovered.replay_wal(&mut connection).await);
        assert_eq!(logged(&db.store).await, Decimal::ONE);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_event_delivered_twice_is_exported_once() {
        let Some(db) = TestDb::new().await else {
            return;
        };
        #[derive(Default)]
        struct Counting(std::sync::Mutex<Vec<Uuid>>);
        #[async_trait::async_trait]
        impl lv_observability::Exporter for Counting {
            fn kind(&self) -> &'static str {
                "webhook"
            }
            async fn export(&self, events: &[lv_observability::LogEvent]) -> Result<(), lv_observability::ExportError> {
                self.0.lock().unwrap().extend(events.iter().map(|e| e.request_id));
                Ok(())
            }
        }
        let counting = Arc::new(Counting::default());
        let hub = lv_observability::ExportHub::new(
            lv_observability::DeliverySettings {
                batch_size: 100,
                flush: Duration::from_millis(10),
                retry_for: Duration::from_secs(1),
                claim_after: Duration::from_secs(1),
                max_backlog: 1000,
                trim_every: Duration::from_secs(30),
            },
            None,
        );
        hub.set(vec![lv_observability::Destination {
            id: "c".into(),
            name: "c".into(),
            owner: lv_observability::Owner::Instance,
            redaction: Default::default(),
            exporter: counting.clone(),
            version: "1".into(),
        }]);
        let dir = scratch();
        let pipeline = UsagePipeline::new(db.store.clone(), config(&dir), None, Some(hub));
        let batch = [event("0.1"), event("0.2")];
        let mut connection = None;
        // Delivered, then delivered again, as after a writer dies between committing and acknowledging.
        pipeline.ship(&mut connection, &batch).await.unwrap();
        pipeline.ship(&mut connection, &batch).await.unwrap();
        pipeline.ship(&mut connection, &[batch[1].clone(), event("0.3")]).await.unwrap();
        for _ in 0..100 {
            if counting.0.lock().unwrap().len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut sent = counting.0.lock().unwrap().clone();
        sent.sort();
        sent.dedup();
        assert_eq!(counting.0.lock().unwrap().len(), 3, "each once");
        assert_eq!(sent.len(), 3);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_torn_last_line_loses_only_that_line() {
        let dir = scratch();
        let wal = Wal::new(dir.clone());
        wal.append(&[event("0.1"), event("0.2")]).unwrap();
        let mut file = std::fs::OpenOptions::new().append(true).open(&wal.path).unwrap();
        file.write_all(b"{\"request_id\":\"torn").unwrap();
        assert_eq!(Wal::read(&wal.path).unwrap().len(), 2);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_dead_writers_batch_is_taken_over() {
        let (Some(db), Ok(url)) = (TestDb::new().await, std::env::var("LV_TEST_REDIS_URL")) else {
            return;
        };
        let dir = scratch();
        let namespace = format!("t{}", Uuid::new_v4().simple());
        let pipeline = Arc::new(UsagePipeline::new(db.store.clone(), config(&dir), Some((&url, &namespace)), None));
        // A writer reads a batch and then dies, never acknowledging it.
        // A loaded machine can take a while to reach Redis: a few tries are allowed.
        let mut redis = None;
        for _ in 0..6 {
            redis = pipeline.connect().await;
            if redis.is_some() {
                break;
            }
        }
        let mut redis = redis.expect("reach Redis");
        let key = pipeline.stream_key.clone();
        let _: () = redis.xgroup_create_mkstream(&key, GROUP, "0").await.unwrap();
        let lost = event("0.7");
        let _: String = redis.xadd(&key, "*", &[("e", serde_json::to_string(&lost).unwrap())]).await.unwrap();
        let options = StreamReadOptions::default().group(GROUP, "doomed").count(10);
        let reply: StreamReadReply = redis.xread_options(&[&key], &[">"], &options).await.unwrap();
        assert_eq!(reply.keys[0].ids.len(), 1);
        assert_eq!(logged(&db.store).await, Decimal::ZERO);

        // Another writer takes it over, and handles ordinary traffic alongside.
        // Taking over waits for the batch to be idle a second, checked once a second, which a loaded
        // machine can stretch well past that: up to 30 s is allowed.
        pipeline.start();
        pipeline.emit(event("0.1"));
        wait_within(&db.store, 2, 1200).await;
        assert_eq!(global_spend(&db.store).await, Decimal::from_str("0.8").unwrap());

        for _ in 0..750 {
            let left: usize = redis.xlen(&key).await.unwrap();
            if left == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let left: usize = redis.xlen(&key).await.unwrap();
        assert_eq!(left, 0, "acknowledged and removed");
        let _: () = redis.del(&key).await.unwrap();
        std::fs::remove_dir_all(dir).ok();
    }
}
