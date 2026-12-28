//! Request logs leaving the gateway (ARCHITECTURE.md §11): the [`LogEvent`] every destination
//! receives, the exporters that send it, and the delivery that gets it there once.

mod delivery;
mod event;
mod exporter;
mod objects;
mod otlp;
mod vendors;
mod webhook;

pub use delivery::{DeliverySettings, Destination, DestinationStats, ExportHub, LeftOut, Owner};
pub use event::{LogAttribution, LogCache, LogError, LogEvent, LogModel, LogUsage, Redaction, SCHEMA};
pub use exporter::{ExportError, Exporter};
pub use objects::{ObjectExporter, json_lines, object_name};
pub use otlp::{OtlpExporter, batch as otlp_batch};
pub use vendors::{
    DatadogExporter, LangfuseExporter, LangsmithExporter, datadog_entries, langfuse_batch, langsmith_batch,
};
pub use webhook::{SIGNATURE_HEADER, WebhookExporter, signature};
