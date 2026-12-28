//! Getting events to destinations (ARCHITECTURE.md §11).
//!
//! Events are handed over once they are on the record, so a destination never hears of a request
//! the totals do not count. With Redis they go into one stream, which every destination reads as a
//! consumer group of its own: each keeps its own place, a slow one holds up no other, and any
//! instance can take over a batch another stopped working on. Without Redis, or while Redis cannot
//! take them, they wait in a bounded queue in this process.
//!
//! A batch is retried with growing pauses for `retry_for`, then given up on and counted as
//! dead-lettered. A refusal that sending again cannot change is given up on at once.
//!
//! Limits: events are handed over after their batch is committed, so a crash between the two loses
//! them for export (never for the totals); events waiting in the in-process queue are lost if the
//! process stops; and past `max_backlog` events the oldest go, even if a destination has not read
//! them.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use chrono::{DateTime, Utc};
use lv_store::UsageEvent;
use redis::{
    AsyncCommands, RedisResult,
    aio::ConnectionManager,
    streams::{
        StreamAutoClaimOptions, StreamAutoClaimReply, StreamId, StreamInfoConsumersReply, StreamInfoGroupsReply,
        StreamPendingReply, StreamReadOptions, StreamReadReply,
    },
};
use tokio::{sync::mpsc, task::JoinHandle, time::Instant};
use uuid::Uuid;

use crate::{ExportError, Exporter, LogEvent, Redaction};

/// Consumer groups are named this, then the destination's id.
const GROUP_PREFIX: &str = "export:";
/// The longest pause between two tries of a batch.
const MOST_BETWEEN_TRIES: Duration = Duration::from_secs(60);
/// A group no instance has read from for this long belongs to a destination that is gone.
const ABANDONED_AFTER: Duration = Duration::from_secs(24 * 3600);
/// The most events waiting in this process for one destination.
const MOST_WAITING_LOCALLY: usize = 100_000;
const REDIS_TIMEOUT: Duration = Duration::from_secs(5);

/// Whose requests a destination hears of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Owner {
    /// Every request: set in the configuration or by an instance administrator.
    Instance,
    Organization(Uuid),
    Team(Uuid),
}

pub struct Destination {
    /// Stable for as long as the destination exists; names its consumer group.
    pub id: String,
    pub name: String,
    pub owner: Owner,
    pub redaction: Redaction,
    pub exporter: Arc<dyn Exporter>,
    /// Changes whenever its settings do, so that a changed destination starts again with them.
    pub version: String,
}

impl Destination {
    /// Whether this destination hears of `event`.
    pub fn wants(&self, event: &UsageEvent) -> bool {
        match self.owner {
            Owner::Instance => true,
            Owner::Organization(id) => event.organization_id == Some(id),
            Owner::Team(id) => event.team_id == Some(id),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DeliverySettings {
    pub batch_size: usize,
    pub flush: Duration,
    pub retry_for: Duration,
    pub claim_after: Duration,
    pub max_backlog: usize,
    /// How often what every destination has read is removed from the stream.
    pub trim_every: Duration,
}

#[derive(Default)]
struct Counters {
    delivered: AtomicU64,
    dead_lettered: AtomicU64,
    failed_attempts: AtomicU64,
    dropped: AtomicU64,
    last_error: Mutex<Option<String>>,
    last_delivered_at: Mutex<Option<DateTime<Utc>>>,
}

/// How a destination is doing, as this instance has seen it.
#[derive(Debug, Clone, PartialEq)]
pub struct DestinationStats {
    pub id: String,
    pub name: String,
    pub owner: Owner,
    pub kind: &'static str,
    /// Events delivered by this instance.
    pub delivered: u64,
    /// Events given up on.
    pub dead_lettered: u64,
    /// Tries that failed, each of which may have been followed by another.
    pub failed_attempts: u64,
    /// Events dropped because too many were waiting in this process.
    pub dropped: u64,
    pub last_error: Option<String>,
    pub last_delivered_at: Option<DateTime<Utc>>,
}

struct Running {
    destination: Arc<Destination>,
    counters: Arc<Counters>,
    local: mpsc::Sender<UsageEvent>,
    /// Kept across restarts, so a changed destination still sends what was waiting for it.
    waiting: Arc<tokio::sync::Mutex<mpsc::Receiver<UsageEvent>>>,
    task: JoinHandle<()>,
}

pub struct ExportHub {
    settings: DeliverySettings,
    redis_url: Option<String>,
    stream_key: String,
    /// For handing events over; each destination reads on a connection of its own, since a
    /// blocking read holds the connection it is on.
    connection: tokio::sync::Mutex<Option<ConnectionManager>>,
    running: Mutex<HashMap<String, Running>>,
    consumer: String,
    trimming: Mutex<Option<JoinHandle<()>>>,
    /// Keys and teams whose requests are exported nowhere.
    left_out: std::sync::RwLock<LeftOut>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeftOut {
    pub keys: HashSet<Uuid>,
    pub teams: HashSet<Uuid>,
}

impl LeftOut {
    fn covers(&self, event: &UsageEvent) -> bool {
        event.api_key_id.is_some_and(|k| self.keys.contains(&k))
            || event.team_id.is_some_and(|t| self.teams.contains(&t))
    }
}

impl Drop for ExportHub {
    fn drop(&mut self) {
        for (_, running) in self.running.lock().unwrap().drain() {
            running.task.abort();
        }
        if let Some(task) = self.trimming.lock().unwrap().take() {
            task.abort();
        }
    }
}

/// Orders stream ids, `<milliseconds>-<sequence>`.
fn parse_id(id: &str) -> Option<(u64, u64)> {
    let (ms, seq) = id.split_once('-')?;
    Some((ms.parse().ok()?, seq.parse().ok()?))
}

fn is_no_group(e: &redis::RedisError) -> bool {
    e.code() == Some("NOGROUP")
}

impl ExportHub {
    /// `redis` is the server's URL and the namespace its keys go under.
    pub fn new(settings: DeliverySettings, redis: Option<(&str, &str)>) -> Arc<Self> {
        let hub = Arc::new(Self {
            settings,
            redis_url: redis.map(|(url, _)| url.to_string()),
            stream_key: redis.map(|(_, namespace)| format!("{namespace}:export")).unwrap_or_default(),
            connection: tokio::sync::Mutex::new(None),
            running: Mutex::new(HashMap::new()),
            consumer: Uuid::new_v4().to_string(),
            trimming: Mutex::new(None),
            left_out: std::sync::RwLock::default(),
        });
        if hub.redis_url.is_some() {
            let weak = Arc::downgrade(&hub);
            *hub.trimming.lock().unwrap() = Some(tokio::spawn(async move {
                let mut connection = None;
                loop {
                    let Some(every) = weak.upgrade().map(|hub| hub.settings.trim_every) else { return };
                    tokio::time::sleep(every).await;
                    let Some(hub) = weak.upgrade() else { return };
                    if connection.is_none() {
                        connection = hub.connect(REDIS_TIMEOUT).await;
                    }
                    if let Some(redis) = connection.as_mut()
                        && let Err(e) = hub.trim(redis).await
                    {
                        tracing::warn!(error = %e, "cannot trim the export stream");
                        connection = None;
                    }
                }
            }));
        }
        hub
    }

    async fn connect(&self, response_timeout: Duration) -> Option<ConnectionManager> {
        let url = self.redis_url.as_deref()?;
        match tokio::time::timeout(REDIS_TIMEOUT, lv_router::redis_connection_waiting(url, response_timeout)).await {
            Ok(Ok(connection)) => Some(connection),
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "cannot reach Redis for log exports");
                None
            }
            Err(_) => {
                tracing::warn!("timed out reaching Redis for log exports");
                None
            }
        }
    }

    /// Replaces the destinations: new ones start, removed ones stop, and changed ones start again.
    /// What a removed destination had not been sent stays in its group until [`Self::forget`].
    pub fn set(self: &Arc<Self>, destinations: Vec<Destination>) {
        let mut running = self.running.lock().unwrap();
        let wanted: HashSet<String> = destinations.iter().map(|d| d.id.clone()).collect();
        running.retain(|id, r| {
            let keep = wanted.contains(id);
            if !keep {
                r.task.abort();
            }
            keep
        });
        for destination in destinations {
            let destination = Arc::new(destination);
            if let Some(current) = running.get_mut(&destination.id) {
                if current.destination.version == destination.version {
                    continue;
                }
                current.task.abort();
                current.destination = destination.clone();
                current.task =
                    tokio::spawn(self.clone().work(destination, current.counters.clone(), current.waiting.clone()));
                continue;
            }
            let (local, waiting) = mpsc::channel(MOST_WAITING_LOCALLY.min(self.settings.max_backlog).max(1));
            let waiting = Arc::new(tokio::sync::Mutex::new(waiting));
            let counters = Arc::new(Counters::default());
            let task = tokio::spawn(self.clone().work(destination.clone(), counters.clone(), waiting.clone()));
            running.insert(destination.id.clone(), Running { destination, counters, local, waiting, task });
        }
    }

    /// Replaces the keys and teams whose requests are exported nowhere.
    pub fn leave_out(&self, left_out: LeftOut) {
        *self.left_out.write().unwrap() = left_out;
    }

    pub fn left_out(&self) -> LeftOut {
        self.left_out.read().unwrap().clone()
    }

    /// Removes what a destination that has been deleted had left in the stream.
    pub async fn forget(&self, id: &str) {
        let Some(mut redis) = self.connect(REDIS_TIMEOUT).await else {
            return;
        };
        let destroyed: RedisResult<i64> = redis.xgroup_destroy(&self.stream_key, format!("{GROUP_PREFIX}{id}")).await;
        if let Err(e) = destroyed {
            tracing::warn!(error = %e, "cannot remove a deleted destination's place in the export stream");
        }
    }

    pub fn destinations(&self) -> Vec<Arc<Destination>> {
        self.running.lock().unwrap().values().map(|r| r.destination.clone()).collect()
    }

    pub fn stats(&self) -> Vec<DestinationStats> {
        let running = self.running.lock().unwrap();
        let mut out: Vec<DestinationStats> = running
            .values()
            .map(|r| DestinationStats {
                id: r.destination.id.clone(),
                name: r.destination.name.clone(),
                owner: r.destination.owner,
                kind: r.destination.exporter.kind(),
                delivered: r.counters.delivered.load(Ordering::Relaxed),
                dead_lettered: r.counters.dead_lettered.load(Ordering::Relaxed),
                failed_attempts: r.counters.failed_attempts.load(Ordering::Relaxed),
                dropped: r.counters.dropped.load(Ordering::Relaxed),
                last_error: r.counters.last_error.lock().unwrap().clone(),
                last_delivered_at: *r.counters.last_delivered_at.lock().unwrap(),
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// How many events each destination's group has yet to read, where Redis can say.
    pub async fn backlog(&self) -> HashMap<String, u64> {
        let mut out = HashMap::new();
        let Some(mut redis) = self.connect(REDIS_TIMEOUT).await else {
            return out;
        };
        let groups: RedisResult<StreamInfoGroupsReply> = redis.xinfo_groups(&self.stream_key).await;
        for group in groups.map(|g| g.groups).unwrap_or_default() {
            if let (Some(id), Some(lag)) = (group.name.strip_prefix(GROUP_PREFIX), group.lag) {
                out.insert(id.to_string(), (lag + group.pending) as u64);
            }
        }
        out
    }

    /// Hands over events that have just gone on the record. Waits only for Redis to take them.
    pub async fn accept(&self, events: &[UsageEvent]) {
        let targets: Vec<(Arc<Destination>, mpsc::Sender<UsageEvent>, Arc<Counters>)> = self
            .running
            .lock()
            .unwrap()
            .values()
            .map(|r| (r.destination.clone(), r.local.clone(), r.counters.clone()))
            .collect();
        let left_out = self.left_out.read().unwrap().clone();
        let wanted: Vec<&UsageEvent> =
            events.iter().filter(|e| !left_out.covers(e) && targets.iter().any(|(d, _, _)| d.wants(e))).collect();
        if wanted.is_empty() {
            return;
        }
        if self.redis_url.is_some() {
            match self.add_to_stream(&wanted).await {
                Ok(()) => return,
                Err(e) => tracing::warn!(error = %e, "cannot hand log exports to Redis; keeping them in this process"),
            }
        }
        for (destination, local, counters) in &targets {
            for event in wanted.iter().filter(|e| destination.wants(e)) {
                if local.try_send((*event).clone()).is_err() {
                    counters.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    async fn add_to_stream(&self, events: &[&UsageEvent]) -> Result<(), String> {
        let mut connection = self.connection.lock().await;
        if connection.is_none() {
            *connection = self.connect(REDIS_TIMEOUT).await;
        }
        let Some(redis) = connection.as_mut() else {
            return Err("Redis is unreachable".into());
        };
        let mut pipe = redis::pipe();
        for event in events {
            let body = serde_json::to_string(event).map_err(|e| e.to_string())?;
            pipe.cmd("XADD")
                .arg(&self.stream_key)
                .arg("MAXLEN")
                .arg("~")
                .arg(self.settings.max_backlog)
                .arg("*")
                .arg("e")
                .arg(body)
                .ignore();
        }
        match tokio::time::timeout(REDIS_TIMEOUT, pipe.query_async::<()>(redis)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                *connection = None;
                Err(e.to_string())
            }
            Err(_) => {
                *connection = None;
                Err("timed out".into())
            }
        }
    }

    /// One destination's worker: what waits in this process first, then the stream.
    async fn work(
        self: Arc<Self>,
        destination: Arc<Destination>,
        counters: Arc<Counters>,
        waiting: Arc<tokio::sync::Mutex<mpsc::Receiver<UsageEvent>>>,
    ) {
        let mut waiting = waiting.lock().await;
        let group = format!("{GROUP_PREFIX}{}", destination.id);
        let mut connection: Option<ConnectionManager> = None;
        let mut grouped = false;
        let mut last_claim = Instant::now() - self.settings.claim_after;
        loop {
            let mut batch = Vec::new();
            while batch.len() < self.settings.batch_size {
                match waiting.try_recv() {
                    Ok(event) => batch.push(event),
                    Err(_) => break,
                }
            }
            if !batch.is_empty() {
                let events: Vec<LogEvent> = batch
                    .iter()
                    .filter(|e| destination.wants(e))
                    .map(|e| LogEvent::from_usage(e, destination.redaction))
                    .collect();
                self.deliver(&destination, &counters, &events, None).await;
                continue;
            }
            if self.redis_url.is_none() {
                // Nothing else to read: wait for the next event, or a little more for a batch to fill.
                if let Some(event) = waiting.recv().await {
                    let mut batch = vec![event];
                    let until = Instant::now() + self.settings.flush;
                    while batch.len() < self.settings.batch_size {
                        match tokio::time::timeout_at(until, waiting.recv()).await {
                            Ok(Some(event)) => batch.push(event),
                            _ => break,
                        }
                    }
                    let events: Vec<LogEvent> = batch
                        .iter()
                        .filter(|e| destination.wants(e))
                        .map(|e| LogEvent::from_usage(e, destination.redaction))
                        .collect();
                    self.deliver(&destination, &counters, &events, None).await;
                }
                continue;
            }
            if connection.is_none() {
                connection = self.connect(self.settings.flush + REDIS_TIMEOUT).await;
                if connection.is_none() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            }
            let redis = connection.as_mut().expect("just connected");
            if !grouped {
                let created: RedisResult<()> = redis.xgroup_create_mkstream(&self.stream_key, &group, "$").await;
                match created {
                    Ok(()) => grouped = true,
                    Err(e) if e.code() == Some("BUSYGROUP") => grouped = true,
                    Err(e) => {
                        tracing::warn!(error = %e, destination = %destination.name, "cannot join the export stream");
                        connection = None;
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                }
            }
            match self.stream_round(redis, &destination, &counters, &group, &mut last_claim).await {
                Ok(_) => {}
                Err(e) => {
                    if is_no_group(&e) {
                        grouped = false;
                    } else {
                        tracing::warn!(error = %e, destination = %destination.name, "lost the export stream; reconnecting");
                        connection = None;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    /// Takes over what was abandoned, or reads what is new, and sends it. Answers whether there was
    /// anything.
    async fn stream_round(
        &self,
        redis: &mut ConnectionManager,
        destination: &Destination,
        counters: &Counters,
        group: &str,
        last_claim: &mut Instant,
    ) -> RedisResult<bool> {
        let mut entries: Vec<StreamId> = Vec::new();
        if last_claim.elapsed() >= self.settings.claim_after {
            *last_claim = Instant::now();
            let options = StreamAutoClaimOptions::default().count(self.settings.batch_size);
            let claimed: StreamAutoClaimReply = redis
                .xautoclaim_options(
                    &self.stream_key,
                    group,
                    &self.consumer,
                    self.settings.claim_after.as_millis() as u64,
                    "0-0",
                    options,
                )
                .await?;
            if !claimed.deleted_ids.is_empty() {
                // Trimmed away while waiting: past `max_backlog`.
                counters.dropped.fetch_add(claimed.deleted_ids.len() as u64, Ordering::Relaxed);
            }
            if !claimed.claimed.is_empty() {
                tracing::info!(events = claimed.claimed.len(), destination = %destination.name, "took over abandoned log exports");
            }
            entries = claimed.claimed;
        }
        if entries.is_empty() {
            let options = StreamReadOptions::default()
                .group(group, &self.consumer)
                .count(self.settings.batch_size)
                .block(self.settings.flush.as_millis() as usize);
            let read: StreamReadReply = redis.xread_options(&[&self.stream_key], &[">"], &options).await?;
            entries = read.keys.into_iter().flat_map(|k| k.ids).collect();
        }
        if entries.is_empty() {
            return Ok(false);
        }
        let ids: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
        let mut events = Vec::new();
        for entry in &entries {
            let body: Option<String> = entry.get("e");
            match body.as_deref().map(serde_json::from_str::<UsageEvent>) {
                Some(Ok(event)) if destination.wants(&event) => {
                    events.push(LogEvent::from_usage(&event, destination.redaction))
                }
                Some(Ok(_)) => {}
                // Unreadable forever, so holding it would only fail it forever.
                _ => tracing::error!(id = %entry.id, "dropping an unreadable log export"),
            }
        }
        if !events.is_empty() {
            self.deliver(destination, counters, &events, Some((redis, group, &ids))).await;
        }
        let _: i64 = redis.xack(&self.stream_key, group, &ids).await?;
        Ok(true)
    }

    /// Sends a batch, trying again with growing pauses for `retry_for`. While it tries, it keeps the
    /// batch claimed, so no other instance takes it over and sends it twice.
    async fn deliver(
        &self,
        destination: &Destination,
        counters: &Counters,
        events: &[LogEvent],
        mut holding: Option<(&mut ConnectionManager, &str, &[String])>,
    ) {
        if events.is_empty() {
            return;
        }
        let started = Instant::now();
        let mut pause = Duration::from_secs(1);
        loop {
            let failure: ExportError = match destination.exporter.export(events).await {
                Ok(()) => {
                    counters.delivered.fetch_add(events.len() as u64, Ordering::Relaxed);
                    *counters.last_delivered_at.lock().unwrap() = Some(Utc::now());
                    return;
                }
                Err(e) => e,
            };
            counters.failed_attempts.fetch_add(1, Ordering::Relaxed);
            *counters.last_error.lock().unwrap() = Some(failure.message.clone());
            if !failure.retryable || started.elapsed() + pause > self.settings.retry_for {
                counters.dead_lettered.fetch_add(events.len() as u64, Ordering::Relaxed);
                tracing::error!(
                    destination = %destination.name,
                    events = events.len(),
                    error = %failure,
                    "gave up sending log exports"
                );
                return;
            }
            tracing::warn!(destination = %destination.name, error = %failure, "log export failed; trying again");
            let mut slept = Duration::ZERO;
            while slept < pause {
                let step = (pause - slept).min(self.settings.claim_after / 2).max(Duration::from_millis(10));
                tokio::time::sleep(step).await;
                slept += step;
                if let Some((redis, group, ids)) = holding.as_mut() {
                    // Claiming them again resets how long they have been idle.
                    let options = redis::streams::StreamClaimOptions::default().with_justid();
                    let kept: RedisResult<Vec<String>> =
                        redis.xclaim_options(&self.stream_key, *group, &self.consumer, 0, ids, options).await;
                    if let Err(e) = kept {
                        tracing::warn!(error = %e, "cannot keep hold of log exports being retried");
                    }
                }
            }
            pause = (pause * 2).min(MOST_BETWEEN_TRIES);
        }
    }

    /// Removes what every group has read, and the groups of destinations long gone.
    async fn trim(&self, redis: &mut ConnectionManager) -> RedisResult<()> {
        let exists: bool = redis.exists(&self.stream_key).await?;
        if !exists {
            return Ok(());
        }
        let groups: StreamInfoGroupsReply = redis.xinfo_groups(&self.stream_key).await?;
        let known: HashSet<String> =
            self.running.lock().unwrap().keys().map(|id| format!("{GROUP_PREFIX}{id}")).collect();
        let now_ms = Utc::now().timestamp_millis().max(0) as u64;
        let abandoned_ms = ABANDONED_AFTER.as_millis() as u64;
        let mut floor: Option<(u64, u64)> = None;
        let mut any = false;
        for group in groups.groups {
            if !group.name.starts_with(GROUP_PREFIX) {
                continue;
            }
            if !known.contains(&group.name) {
                let consumers: StreamInfoConsumersReply = redis.xinfo_consumers(&self.stream_key, &group.name).await?;
                let gone = if consumers.consumers.is_empty() {
                    parse_id(&group.last_delivered_id).is_some_and(|(ms, _)| now_ms.saturating_sub(ms) > abandoned_ms)
                } else {
                    consumers.consumers.iter().all(|c| c.idle as u64 > abandoned_ms)
                };
                if gone {
                    let _: i64 = redis.xgroup_destroy(&self.stream_key, &group.name).await?;
                    tracing::info!(group = %group.name, "removed the export stream's place for a destination long gone");
                    continue;
                }
            }
            any = true;
            let mut at = group.last_delivered_id.clone();
            if group.pending > 0 {
                let pending: StreamPendingReply = redis.xpending(&self.stream_key, &group.name).await?;
                if let StreamPendingReply::Data(data) = pending {
                    at = data.start_id;
                }
            }
            if let Some(id) = parse_id(&at) {
                floor = Some(floor.map_or(id, |f| f.min(id)));
            }
        }
        match (any, floor) {
            (true, Some((ms, seq))) => {
                let _: i64 = redis::cmd("XTRIM")
                    .arg(&self.stream_key)
                    .arg("MINID")
                    .arg(format!("{ms}-{seq}"))
                    .query_async(redis)
                    .await?;
            }
            (false, _) => {
                // No destination reads it any more.
                let _: i64 = redis.del(&self.stream_key).await?;
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_ids_order_by_time_then_sequence() {
        assert!(parse_id("1700000000000-5").unwrap() < parse_id("1700000000001-0").unwrap());
        assert!(parse_id("1700000000000-5").unwrap() > parse_id("1700000000000-4").unwrap());
        assert_eq!(parse_id("nonsense"), None);
    }

    #[test]
    fn a_destination_hears_only_of_its_owners_requests() {
        struct Nowhere;
        #[async_trait::async_trait]
        impl Exporter for Nowhere {
            fn kind(&self) -> &'static str {
                "webhook"
            }
            async fn export(&self, _: &[LogEvent]) -> Result<(), ExportError> {
                Ok(())
            }
        }
        let (team, org) = (Uuid::now_v7(), Uuid::now_v7());
        let at = |owner| Destination {
            id: "d".into(),
            name: "d".into(),
            owner,
            redaction: Redaction::default(),
            exporter: Arc::new(Nowhere),
            version: "1".into(),
        };
        let ours = UsageEvent { team_id: Some(team), organization_id: Some(org), ..Default::default() };
        let theirs =
            UsageEvent { team_id: Some(Uuid::now_v7()), organization_id: Some(Uuid::now_v7()), ..Default::default() };
        assert!(at(Owner::Instance).wants(&ours) && at(Owner::Instance).wants(&theirs));
        assert!(at(Owner::Team(team)).wants(&ours) && !at(Owner::Team(team)).wants(&theirs));
        assert!(at(Owner::Organization(org)).wants(&ours) && !at(Owner::Organization(org)).wants(&theirs));
        let key = Uuid::now_v7();
        let by_key = LeftOut { keys: HashSet::from([key]), ..Default::default() };
        assert!(by_key.covers(&UsageEvent { api_key_id: Some(key), ..Default::default() }));
        assert!(!by_key.covers(&ours));
        let by_team = LeftOut { teams: HashSet::from([team]), ..Default::default() };
        assert!(by_team.covers(&ours) && !by_team.covers(&theirs));
    }
}
