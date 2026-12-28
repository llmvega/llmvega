//! The instance's settings as a whole: the configuration file as written, with its secrets hidden,
//! what has been changed while running on top of it, and whether mail can be sent.

use std::sync::Arc;

use axum::{Json, extract::State, http::StatusCode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ApiResult, Principal, Problem, Res, ok};
use crate::AppState;

type St = State<Arc<AppState>>;

/// Something saved while running that the configuration file does not show.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct RuntimeChange {
    /// `routing`, `cache`, `prices`, `sso_providers`, `log_destinations`, `alert_rules`, `guardrails` or `branding`.
    area: String,
    /// Whether the area's settings replace the file's, as routing's and the cache's do; otherwise
    /// what is saved is added to the file's.
    replaces_file: bool,
    /// How many are saved; one for settings that replace the file's.
    count: usize,
    updated_by: Option<String>,
    updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// The configuration in effect.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct EffectiveConfig {
    /// The configuration file as written: `${env:...}` and `${secret:...}` references stay
    /// references, and anything secret written into it reads `(hidden)`.
    file: Value,
    /// What was saved while running, which the file does not show.
    changed_while_running: Vec<RuntimeChange>,
    /// Whether mail can be sent: invitations, password resets and alerts need it.
    email_configured: bool,
}

/// The whole configuration, so only for those who may read the instance's audit log.
pub(crate) async fn config(State(st): St, p: Principal) -> ApiResult {
    p.require("audit:read", "audit:read", Res::Instance)?;
    let mut changes = Vec::new();
    if let Ok(s) = p.db() {
        let added = |area: &str, count: usize| RuntimeChange {
            area: area.into(),
            replaces_file: false,
            count,
            updated_by: None,
            updated_at: None,
        };
        if let Some(r) = s.router_settings().await? {
            changes.push(RuntimeChange {
                area: "routing".into(),
                replaces_file: true,
                count: 1,
                updated_by: Some(r.updated_by),
                updated_at: Some(r.updated_at),
            });
        }
        if let Some(b) = s.branding().await? {
            changes.push(RuntimeChange {
                area: "branding".into(),
                replaces_file: false,
                count: 1,
                updated_by: Some(b.updated_by),
                updated_at: Some(b.updated_at),
            });
        }
        if let Some(c) = s.cache_settings().await? {
            changes.push(RuntimeChange {
                area: "cache".into(),
                replaces_file: true,
                count: 1,
                updated_by: Some(c.updated_by),
                updated_at: Some(c.updated_at),
            });
        }
        for (area, count) in [
            ("prices", s.list_price_overrides().await?.len()),
            ("sso_providers", s.list_sso_providers().await?.len()),
            ("log_destinations", s.list_log_destinations().await?.len()),
            ("alert_rules", s.list_alert_rules().await?.len()),
            ("guardrails", s.list_guardrails().await?.len()),
        ] {
            if count > 0 {
                changes.push(added(area, count));
            }
        }
    }
    ok(EffectiveConfig {
        file: st.config_shown.clone(),
        changed_while_running: changes,
        email_configured: st.mailer.is_some(),
    })
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EmailTestBody {
    /// Who is sent the test message.
    to: String,
}

/// How sending went.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct EmailTestResult {
    sent: bool,
    /// What the mail server or the address was wrong about.
    error: Option<String>,
}

/// Sends one message now, to check the mail settings. Nothing else is recorded or sent.
pub(crate) async fn test_email(State(st): St, p: Principal, Json(b): Json<EmailTestBody>) -> ApiResult {
    p.require("alerts:write", "alerts:read", Res::Instance)?;
    let to = b.to.trim();
    if to.is_empty() || to.len() > 320 || !to.contains('@') {
        return Err(Problem::invalid("`to` must be an email address"));
    }
    let mailer = st.mailer.as_ref().ok_or_else(|| {
        Problem::new(StatusCode::CONFLICT, "conflict", "email is not configured (`email` and `server.public_url`)")
    })?;
    let outcome = mailer
        .send(
            to,
            "[LLMVega] Test message",
            "This is a test of this gateway's mail settings. Invitations, password resets and alerts will arrive like this.\n"
                .into(),
        )
        .await;
    ok(match outcome {
        Ok(()) => EmailTestResult { sent: true, error: None },
        Err(e) => EmailTestResult { sent: false, error: Some(e) },
    })
}
