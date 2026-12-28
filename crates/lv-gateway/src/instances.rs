//! Each instance says it is alive in the database, so any one of them can say what the others are
//! doing, and keeps what its deployment health checks found.

use std::{sync::atomic::Ordering, time::Duration};

use lv_core::HealthReport;
use lv_store::{Heartbeat, NewHealthCheck};

use crate::AppState;

/// How often an instance says it is alive.
pub(crate) const HEARTBEAT: Duration = Duration::from_secs(15);

/// Silent for longer than this, an instance is taken to have stopped.
pub(crate) const SILENT_AFTER: Duration = Duration::from_secs(45);

/// `LLMVEGA_INSTANCE_NAME`, else the host's name, else part of its id.
pub(crate) fn name_for(id: uuid::Uuid) -> String {
    ["LLMVEGA_INSTANCE_NAME", "HOSTNAME"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .map(|v| v.trim().chars().take(128).collect::<String>())
        .find(|v| !v.is_empty())
        .unwrap_or_else(|| format!("instance-{}", &id.simple().to_string()[..8]))
}

/// Whether this instance says it is ready: not shutting down, and not asked to drain.
pub(crate) fn is_ready(st: &AppState) -> bool {
    st.ready.load(Ordering::SeqCst) && !st.drained.load(Ordering::SeqCst)
}

/// Says this instance is alive, and takes up whether it has been asked to drain. Said twice when
/// that changes, so the table shows at once what it now says about being ready.
pub(crate) async fn heartbeat(st: &AppState) {
    let Some(store) = &st.store else {
        return;
    };
    for _ in 0..2 {
        let beat = Heartbeat {
            id: st.instance_id,
            name: &st.instance_name,
            version: env!("CARGO_PKG_VERSION"),
            started_at: st.started_at,
            ready: is_ready(st),
        };
        match store.system().heartbeat(&beat).await {
            Ok(drain) => {
                if st.drained.swap(drain, Ordering::SeqCst) == drain {
                    return;
                }
                if drain {
                    tracing::warn!("asked to drain: no longer ready, still answering what comes");
                } else {
                    tracing::info!("asked to take requests again: ready");
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot say this instance is alive");
                return;
            }
        }
    }
}

/// Keeps what a round of health checks found, for its history.
pub(crate) async fn record(st: &AppState, reports: &[HealthReport]) {
    let Some(store) = &st.store else {
        return;
    };
    let checks: Vec<NewHealthCheck> = reports
        .iter()
        .map(|r| NewHealthCheck {
            deployment_id: r.id.clone(),
            model_group: r.group.clone(),
            provider: r.provider.clone(),
            healthy: r.healthy,
            latency_ms: r.latency_ms,
            error: r.error.as_ref().map(|e| e.chars().take(1000).collect()),
        })
        .collect();
    if let Err(e) = store.system().record_health_checks(st.instance_id, &checks).await {
        tracing::warn!(error = %e, "cannot keep the health checks' results");
    }
}
