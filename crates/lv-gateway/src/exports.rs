//! Where request logs go (ARCHITECTURE.md §11): the destinations named in the configuration and
//! those added through the management API, kept in the export hub that sends to them.

use std::sync::Arc;

use lv_config::{DestinationConfig, DestinationKind, ExportsConfig};
use lv_observability::{
    DatadogExporter, DeliverySettings, Destination, Exporter, LangfuseExporter, LangsmithExporter, LeftOut,
    ObjectExporter, OtlpExporter, Owner, Redaction, WebhookExporter,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    AppState,
    cache::{azure_target, s3_target},
};

/// What a stored destination's settings are sealed under.
pub(crate) fn destination_context(id: Uuid) -> String {
    format!("log_destination:{id}")
}

pub(crate) fn delivery_settings(c: &ExportsConfig) -> DeliverySettings {
    DeliverySettings {
        batch_size: c.batch_size,
        flush: std::time::Duration::from_millis(c.flush_ms),
        retry_for: std::time::Duration::from_secs(c.retry_for_secs),
        claim_after: std::time::Duration::from_secs(c.claim_after_secs),
        max_backlog: c.max_backlog,
        trim_every: std::time::Duration::from_secs(30),
    }
}

fn normalized(url: &str) -> Option<reqwest::Url> {
    reqwest::Url::parse(url).ok().filter(|u| matches!(u.scheme(), "http" | "https"))
}

/// Whether an organization's or a team's destination may send where `d` says. Its address must be
/// one of `exports.allowed_destinations` or under one at a `/`, compared after both are normalized,
/// so that neither `https://a.example.evil.net` nor `https://a.example/x/../../` gets past
/// `https://a.example/x/`. An address with a user name or password in it is refused outright.
pub(crate) fn tenant_may_send(c: &ExportsConfig, d: &DestinationConfig) -> bool {
    let Some(url) = d.base_url().as_deref().and_then(normalized) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let url = url.as_str();
    c.allowed_destinations.iter().filter_map(|p| normalized(p)).any(|prefix| {
        let prefix = prefix.as_str();
        url == prefix || url.strip_prefix(prefix).is_some_and(|rest| prefix.ends_with('/') || rest.starts_with('/'))
    })
}

/// The exporter `d` describes. A tenant's S3 destination must bring its own keys: it never borrows
/// the gateway's `AWS_*` credentials.
pub(crate) fn exporter_for(d: &DestinationConfig, tenant: bool) -> Result<Arc<dyn Exporter>, String> {
    Ok(match d.kind {
        DestinationKind::Webhook => {
            let w = d.webhook.as_ref().ok_or("a webhook destination needs `webhook`")?;
            Arc::new(WebhookExporter::new(&w.url, &w.headers, w.signing_secret.as_deref())?)
        }
        DestinationKind::Otlp => {
            let o = d.otlp.as_ref().ok_or("an otlp destination needs `otlp`")?;
            Arc::new(OtlpExporter::new(&o.endpoint, &o.headers)?)
        }
        DestinationKind::S3 => {
            let s3 = d.s3.as_ref().ok_or("an s3 destination needs `s3`")?;
            let writer = lv_cache::s3_writer(&s3_target(s3, "s3", !tenant)?).map_err(|e| e.0)?;
            Arc::new(ObjectExporter::new("s3", writer))
        }
        DestinationKind::Azure => {
            let azure = d.azure.as_ref().ok_or("an azure destination needs `azure`")?;
            let writer = lv_cache::azure_writer(&azure_target(azure, "azure")?).map_err(|e| e.0)?;
            Arc::new(ObjectExporter::new("azure", writer))
        }
        DestinationKind::Langfuse => {
            let l = d.langfuse.as_ref().ok_or("a langfuse destination needs `langfuse`")?;
            Arc::new(LangfuseExporter::new(&l.host, &l.public_key, &l.secret_key)?)
        }
        DestinationKind::Langsmith => {
            let l = d.langsmith.as_ref().ok_or("a langsmith destination needs `langsmith`")?;
            Arc::new(LangsmithExporter::new(&l.endpoint, &l.api_key, &l.project)?)
        }
        DestinationKind::Datadog => {
            let dd = d.datadog.as_ref().ok_or("a datadog destination needs `datadog`")?;
            Arc::new(DatadogExporter::new(&dd.intake(), &dd.api_key, &dd.service, &dd.tags)?)
        }
    })
}

/// Changes whenever anything about `d` does.
fn version_of(d: &DestinationConfig) -> String {
    hex::encode(Sha256::digest(serde_json::to_vec(d).unwrap_or_default()))
}

pub(crate) fn destination(id: String, owner: Owner, d: &DestinationConfig) -> Result<Destination, String> {
    Ok(Destination {
        id,
        name: d.name.clone(),
        owner,
        redaction: Redaction { include_bodies: d.include_bodies, redact_identities: d.redact_identities },
        exporter: exporter_for(d, owner != Owner::Instance)?,
        version: version_of(d),
    })
}

/// The id a destination from the configuration file goes by.
pub(crate) fn file_id(name: &str) -> String {
    format!("file-{name}")
}

pub(crate) fn owner_of(row: &lv_store::StoredLogDestination) -> Option<Owner> {
    match (row.owner_type.as_str(), row.owner_id) {
        ("instance", None) => Some(Owner::Instance),
        ("organization", Some(id)) => Some(Owner::Organization(id)),
        ("team", Some(id)) => Some(Owner::Team(id)),
        _ => None,
    }
}

/// A stored destination's settings, unsealed.
pub(crate) fn open_stored(state: &AppState, row: &lv_store::StoredLogDestination) -> Option<DestinationConfig> {
    let keyring = state.keyring.as_ref()?;
    let plain = keyring.open(&destination_context(row.id), &row.sealed)?;
    serde_json::from_slice(&plain).ok()
}

/// Puts the destinations from the configuration and the database in use. On a failure to read the
/// database, those in use stay.
pub(crate) async fn refresh(state: &AppState) {
    let Some(hub) = &state.exports else {
        return;
    };
    let mut out = Vec::new();
    for d in state.exports_config.destinations.iter().filter(|d| d.enabled) {
        match destination(file_id(&d.name), Owner::Instance, d) {
            Ok(destination) => out.push(destination),
            Err(e) => tracing::error!(destination = %d.name, error = %e, "cannot set up a log destination"),
        }
    }
    if let Some(store) = &state.store {
        match store.not_exported().await {
            Ok((keys, teams)) => {
                hub.leave_out(LeftOut { keys: keys.into_iter().collect(), teams: teams.into_iter().collect() })
            }
            Err(e) => tracing::warn!(error = %e, "cannot load which keys and teams are left out of exports"),
        }
        let rows = match store.list_log_destinations().await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(error = %e, "cannot load log destinations; those in use stay");
                return;
            }
        };
        for row in rows.iter().filter(|r| r.enabled) {
            let Some(owner) = owner_of(row) else { continue };
            let Some(d) = open_stored(state, row) else {
                tracing::error!(destination = %row.id, "cannot read a log destination's settings (is a key missing from `secrets`?)");
                continue;
            };
            // Checked again here: the allowed addresses may have narrowed since it was saved.
            if owner != Owner::Instance && !tenant_may_send(&state.exports_config, &d) {
                tracing::warn!(destination = %row.id, "a log destination's address is no longer allowed; not sending to it");
                continue;
            }
            match destination(row.id.to_string(), owner, &d) {
                Ok(destination) => out.push(destination),
                Err(e) => tracing::error!(destination = %row.id, error = %e, "cannot set up a log destination"),
            }
        }
    }
    hub.set(out);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn webhook(url: &str) -> DestinationConfig {
        DestinationConfig {
            name: "d".into(),
            webhook: Some(lv_config::WebhookConfig { url: url.into(), ..Default::default() }),
            ..Default::default()
        }
    }

    #[test]
    fn tenants_send_only_where_they_are_allowed_to() {
        let c = ExportsConfig {
            allowed_destinations: vec![
                "https://hooks.example.com".into(),
                "https://logs.example.org/ingest/".into(),
                "https://intake.example.net/v1".into(),
                "https://svc:token@creds.example.com/".into(),
            ],
            ..Default::default()
        };
        for allowed in [
            "https://hooks.example.com",
            "https://hooks.example.com/",
            "https://hooks.example.com/a/b",
            "https://HOOKS.example.com/a",
            "https://logs.example.org/ingest/team-7",
            "https://intake.example.net/v1",
            "https://intake.example.net/v1/team-7",
        ] {
            assert!(tenant_may_send(&c, &webhook(allowed)), "{allowed}");
        }
        for refused in [
            "https://hooks.example.com.evil.net/",
            "https://hooks.example.com@evil.net/",
            "https://user:pass@hooks.example.com/",
            "http://hooks.example.com/",
            "https://hooks.example.co/",
            "https://logs.example.org/ingest/../admin",
            "https://logs.example.org/ingestion",
            "https://logs.example.org/",
            // A prefix without a closing `/` still ends at one.
            "https://intake.example.net/v10",
            "https://intake.example.net/v1-admin",
            // Credentials in an address are refused even where the allowed address has them.
            "https://svc:token@creds.example.com/",
            "https://svc:token@creds.example.com/team-7",
            "not a url",
        ] {
            assert!(!tenant_may_send(&c, &webhook(refused)), "{refused}");
        }
        assert!(!tenant_may_send(&ExportsConfig::default(), &webhook("https://hooks.example.com/")), "none by default");
    }

    #[test]
    fn a_tenants_bucket_needs_keys_of_its_own() {
        let d = DestinationConfig {
            name: "d".into(),
            kind: DestinationKind::S3,
            s3: Some(lv_config::S3Config { bucket: "b".into(), region: "eu-west-1".into(), ..Default::default() }),
            ..Default::default()
        };
        // Whatever `AWS_*` this process has: an organization's or a team's destination is never
        // offered them, and so is told it needs keys, not that the variables are missing.
        for owner in [Owner::Team(Uuid::now_v7()), Owner::Organization(Uuid::now_v7())] {
            let error = destination("x".into(), owner, &d).err().unwrap();
            assert!(error.contains("needs `access_key_id`"), "{error}");
        }
        let instance = destination("x".into(), Owner::Instance, &d).err();
        assert!(instance.as_ref().is_none_or(|e| e.contains("AWS_")), "the instance's may use them: {instance:?}");
    }

    #[test]
    fn any_change_is_a_new_version() {
        let one = webhook("https://a.example/");
        let mut two = one.clone();
        two.include_bodies = true;
        assert_ne!(version_of(&one), version_of(&two));
        assert_eq!(version_of(&one), version_of(&one.clone()));
    }
}
