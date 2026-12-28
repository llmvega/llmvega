//! Scheduled work on keys: rotation and expiry warnings. Every instance runs this; claims in the
//! database keep them from doing the same key twice.

use chrono::{Duration, Utc};
use lv_config::SecretDestination;
use lv_store::{Actor, ApiKey, keys};
use serde_json::json;
use uuid::Uuid;

use crate::AppState;

/// How long a claimed rotation waits before another attempt, if delivery fails.
const ROTATION_RETRY_SECS: f64 = 900.0;
const BATCH: i64 = 100;

/// The signature a receiver checks: `HMAC-SHA256(secret, "<timestamp>.<body>")`. The timestamp lets
/// it refuse replays.
pub(crate) fn sign_webhook(secret: &str, timestamp: i64, body: &str) -> String {
    hex::encode(keys::hash(secret.as_bytes(), &format!("{timestamp}.{body}")))
}

fn scheduler() -> Actor {
    Actor { kind: "scheduler", id: "keys".into(), request_id: None, if_match: None }
}

/// Writes a key's secret to a secret manager, at the name the destination gives for this key.
pub(crate) async fn store_secret(
    state: &AppState,
    destination: &SecretDestination,
    key_id: Uuid,
    plaintext: &str,
) -> Result<(), String> {
    let managers = state.secret_managers.as_ref().ok_or("no secret managers are configured")?;
    managers.write(&destination.manager, &destination.name_for(&key_id.to_string()), plaintext).await
}

/// Every secret manager a rotated key's new secret goes to: the rotation's own, and wherever keys'
/// secrets are kept, each place once.
fn rotation_destinations(state: &AppState) -> Vec<&SecretDestination> {
    let mut out: Vec<&SecretDestination> = Vec::new();
    let rotation = state.key_rotation.as_ref().and_then(|r| r.secret_manager.as_ref());
    for d in rotation.into_iter().chain(state.key_storage.as_ref()) {
        if !out.iter().any(|o| o.manager == d.manager && o.name == d.name) {
            out.push(d);
        }
    }
    out
}

/// Delivers a new secret first and commits it only once every receiver has accepted it. If this
/// fails either way the old secret keeps working, whereas committing first could leave a key with a
/// secret nobody ever received. A receiver may therefore hold a secret that never took effect: the
/// event states the key's prefix, and the next attempt sends another.
async fn rotate_one(state: &AppState, key: &ApiKey) -> Result<(), String> {
    let (Some(config), Some(pepper), Some(store)) = (&state.key_rotation, &state.key_pepper, &state.store) else {
        return Err("rotation is not configured".into());
    };
    let secret = keys::generate();
    let grace_until = key.rotation_grace_secs.filter(|g| *g > 0).map(|g| Utc::now() + Duration::seconds(g));
    if let (Some(url), Some(signing_secret)) = (&config.webhook_url, &config.signing_secret) {
        let body = json!({
            "type": "key.rotated",
            "key_id": key.id,
            "name": key.name,
            "key": secret.plaintext,
            "key_prefix": secret.display_prefix,
            "user_id": key.user_id,
            "team_id": key.team_id,
            "project_id": key.project_id,
            "organization_id": key.organization_id,
            "previous_key_valid_until": grace_until,
        })
        .to_string();
        let timestamp = Utc::now().timestamp();
        let response = state
            .http
            .post(url)
            .header("content-type", "application/json")
            .header("x-llmvega-timestamp", timestamp)
            .header("x-llmvega-signature", sign_webhook(signing_secret, timestamp, &body))
            .body(body)
            .send()
            .await
            // Without the URL: it can hold a credential of its own.
            .map_err(|e| e.without_url().to_string())?;
        if !response.status().is_success() {
            return Err(format!("the receiver answered {}", response.status()));
        }
    }
    for destination in rotation_destinations(state) {
        store_secret(state, destination, key.id, &secret.plaintext).await?;
    }
    store
        .rotate_key(
            &scheduler(),
            key.id,
            &keys::hash(pepper, &secret.plaintext),
            &secret.display_prefix,
            &secret.last4,
            grace_until,
        )
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

async fn warn_of_expiry(state: &AppState) {
    let (Some(store), Some(mailer), Some(days)) = (&state.store, &state.mailer, state.key_expiry_alert_days) else {
        return;
    };
    let claimed = match store.claim_expiring_keys((days * 86_400) as f64, BATCH).await {
        Ok(claimed) => claimed,
        Err(e) => {
            tracing::warn!(error = %e, "cannot look for expiring keys");
            return;
        }
    };
    for (key, email) in claimed {
        // A key with no person behind it has nobody to tell. Its team sees the date in its key list.
        let Some(email) = email else { continue };
        let name = key.name.as_deref().unwrap_or("(unnamed)");
        let expires = key.expires_at.map(|e| e.to_rfc2822()).unwrap_or_default();
        let body = format!(
            "The API key {name} ({}...{}) expires on {expires}.\n\nRotate or replace it before then, or requests made with it will be refused.\n",
            key.key_prefix, key.key_last4
        );
        if let Err(e) = mailer.send(&email, "An API key is about to expire", body).await {
            tracing::warn!(key = %key.id, error = %e, "cannot send a key-expiry warning");
            let _ = store.release_expiry_alert(key.id).await;
        }
    }
}

/// One pass of everything due now.
pub async fn run_key_maintenance(state: &AppState) {
    warn_of_expiry(state).await;
    crate::alerts::tidy(state).await;
    if let Some(store) = &state.store {
        match store.reap_background_responses().await {
            Ok(0) => {}
            Ok(n) => {
                tracing::warn!(count = n, "marked background responses failed whose instance stopped running them")
            }
            Err(e) => tracing::warn!(error = %e, "cannot look for interrupted background responses"),
        }
    }
    crate::focus::run_due(state).await;
    crate::budgets::reset_due(state, Utc::now()).await;
    if let Some(store) = &state.store
        && let Err(e) = store.tidy_exports().await
    {
        tracing::warn!(error = %e, "cannot tidy exports");
    }
    if let Some(budgets) = &state.budgets {
        // Windows may have moved; counters are keyed by them, so what is cached must not lag.
        budgets.clear();
    }
    let Some(store) = &state.store else {
        return;
    };
    if state.key_rotation.is_none() {
        return;
    }
    let due = match store.claim_due_rotations(BATCH, ROTATION_RETRY_SECS).await {
        Ok(due) => due,
        Err(e) => {
            tracing::warn!(error = %e, "cannot look for keys due for rotation");
            return;
        }
    };
    for key in &due {
        match rotate_one(state, key).await {
            Ok(()) => tracing::info!(key = %key.id, "rotated a key on schedule"),
            Err(e) => tracing::warn!(key = %key.id, error = %e, "scheduled rotation failed; will retry"),
        }
    }
    if !due.is_empty() {
        state.auth_cache.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_signatures_cover_time_and_body() {
        let a = sign_webhook("secret", 100, "{}");
        assert_eq!(a, sign_webhook("secret", 100, "{}"));
        assert_ne!(a, sign_webhook("secret", 101, "{}"));
        assert_ne!(a, sign_webhook("secret", 100, "{ }"));
        assert_ne!(a, sign_webhook("other", 100, "{}"));
    }
}
