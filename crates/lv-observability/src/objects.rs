//! Batches as gzip-compressed JSON lines in an object store (S3, GCS through its S3 API, Azure Blob),
//! one object per batch, under `<prefix>/<yyyy>/<mm>/<dd>/<hh>/`, named so that objects sort by time
//! and two instances never write the same name.

use std::{io::Write, sync::Arc};

use async_trait::async_trait;
use chrono::Utc;
use flate2::{Compression, write::GzEncoder};
use lv_cache::ObjectWriter;
use uuid::Uuid;

use crate::{
    LogEvent,
    exporter::{ExportError, Exporter},
};

pub struct ObjectExporter {
    kind: &'static str,
    writer: Arc<dyn ObjectWriter>,
}

impl ObjectExporter {
    /// `kind` is `s3` or `azure`.
    pub fn new(kind: &'static str, writer: Arc<dyn ObjectWriter>) -> Self {
        Self { kind, writer }
    }
}

/// The object's body: one event per line, compressed.
pub fn json_lines(events: &[LogEvent]) -> Result<Vec<u8>, String> {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    for event in events {
        serde_json::to_writer(&mut gzip, event).map_err(|e| e.to_string())?;
        gzip.write_all(b"\n").map_err(|e| e.to_string())?;
    }
    gzip.finish().map_err(|e| e.to_string())
}

/// Where a batch written now goes.
pub fn object_name(now: chrono::DateTime<Utc>) -> String {
    format!("{}/{}-{}.jsonl.gz", now.format("%Y/%m/%d/%H"), now.format("%Y%m%dT%H%M%S%.3fZ"), Uuid::now_v7().simple())
}

#[async_trait]
impl Exporter for ObjectExporter {
    fn kind(&self) -> &'static str {
        self.kind
    }

    async fn export(&self, events: &[LogEvent]) -> Result<(), ExportError> {
        let body = json_lines(events)
            .map_err(|_| ExportError::permanent(format!("{}: could not compress the batch", self.kind)))?;
        // The object stores' errors say what kind of failure and nothing about where. Any of them
        // could pass: a refused credential can be put right while the batch waits.
        self.writer.write(&object_name(Utc::now()), body).await.map_err(|e| ExportError::retryable(e.0))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use flate2::read::GzDecoder;

    use super::*;

    #[test]
    fn a_batch_is_one_line_per_event_compressed() {
        let events = [LogEvent::test_event(), LogEvent::test_event()];
        let mut text = String::new();
        GzDecoder::new(json_lines(&events).unwrap().as_slice()).read_to_string(&mut text).unwrap();
        let lines: Vec<LogEvent> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines, events);
    }

    #[test]
    fn objects_are_filed_by_hour_and_never_share_a_name() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-11-07T09:05:03.250Z").unwrap().with_timezone(&Utc);
        let one = object_name(at);
        assert!(one.starts_with("2026/11/07/09/20261107T090503.250Z-"), "{one}");
        assert!(one.ends_with(".jsonl.gz"));
        assert_ne!(one, object_name(at));
    }
}
