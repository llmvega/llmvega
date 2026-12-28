//! The dashboard's name, logo and colour, shown on the sign-in page too, so to anyone.

use axum::Json;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ApiResult, Principal, Problem, Res, no_content, ok};
use crate::AppState;

/// The largest logo, decoded.
pub(crate) const LOGO_BYTES: usize = 256 * 1024;

/// How the dashboard looks. What is left out keeps the default.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Branding {
    /// Shown in place of `LLMVega`, at most 60 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    /// A PNG, JPEG or WebP image as a `data:` URL, at most 256 KiB once decoded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) logo: Option<String>,
    /// The colour of buttons and links, as `#rrggbb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) primary_color: Option<String>,
}

/// The branding in use, and who last changed it.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct BrandingView {
    #[serde(flatten)]
    branding: Branding,
    updated_by: Option<String>,
    updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl Branding {
    /// What is wrong with it, or nothing.
    pub(crate) fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(name) = &self.name {
            let name = name.trim();
            if name.is_empty() {
                out.push("name: leave it out rather than empty".into());
            } else if name.chars().count() > 60 {
                out.push("name: at most 60 characters".into());
            } else if name.chars().any(char::is_control) {
                out.push("name: no control characters".into());
            }
        }
        if let Some(logo) = &self.logo
            && let Err(e) = logo_problem(logo)
        {
            out.push(format!("logo: {e}"));
        }
        if let Some(c) = &self.primary_color
            && !(c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|h| h.is_ascii_hexdigit()))
        {
            out.push("primary_color: a colour as #rrggbb".into());
        }
        out
    }

    /// For the audit log: whether there is a logo, not the image.
    fn audited(&self) -> Value {
        json!({"name": self.name, "logo": self.logo.as_ref().map(|_| "(image)"), "primary_color": self.primary_color})
    }

    fn trimmed(mut self) -> Self {
        self.name = self.name.map(|n| n.trim().to_string());
        self
    }
}

fn logo_problem(logo: &str) -> Result<(), String> {
    let (kind, data) = ["png", "jpeg", "webp"]
        .iter()
        .find_map(|k| logo.strip_prefix(&format!("data:image/{k};base64,")).map(|d| (*k, d)))
        .ok_or("a PNG, JPEG or WebP image as a data: URL")?;
    if data.len() > LOGO_BYTES.div_ceil(3) * 4 + 4 {
        return Err("at most 256 KiB".into());
    }
    let bytes = STANDARD.decode(data).map_err(|_| "not valid base64")?;
    if bytes.len() > LOGO_BYTES {
        return Err("at most 256 KiB".into());
    }
    let looks_right = match kind {
        "png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        _ => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
    };
    if !looks_right {
        return Err(format!("not a {} image", kind.to_uppercase()));
    }
    Ok(())
}

/// The branding saved, or the default look. Unreadable saved branding counts as none.
pub(crate) async fn current(st: &AppState) -> Branding {
    let Some(store) = &st.store else { return Branding::default() };
    match store.branding().await {
        Ok(Some(saved)) => serde_json::from_value(saved.settings).unwrap_or_default(),
        _ => Branding::default(),
    }
}

async fn view(p: &Principal) -> Result<BrandingView, Problem> {
    let saved = p.db()?.branding().await?;
    Ok(BrandingView {
        branding: saved.as_ref().and_then(|s| serde_json::from_value(s.settings.clone()).ok()).unwrap_or_default(),
        updated_by: saved.as_ref().map(|s| s.updated_by.clone()),
        updated_at: saved.as_ref().map(|s| s.updated_at),
    })
}

pub(crate) async fn get_branding(p: Principal) -> ApiResult {
    p.require("roles:read", "roles:read", Res::Instance)?;
    ok(view(&p).await?)
}

/// Replaces the branding, for everyone and on the sign-in page.
pub(crate) async fn put_branding(p: Principal, Json(body): Json<Value>) -> ApiResult {
    p.require("roles:write", "roles:read", Res::Instance)?;
    let branding: Branding =
        serde_json::from_value(body).map_err(|e| Problem::invalid(format!("not branding: {e}")))?;
    let problems = branding.problems();
    if !problems.is_empty() {
        return Err(Problem::invalid(problems.join("; ")));
    }
    let branding = branding.trimmed();
    let s = p.db()?;
    let before = s.branding().await?.and_then(|b| serde_json::from_value::<Branding>(b.settings).ok());
    let value = serde_json::to_value(&branding).map_err(|_| Problem::invalid("cannot save this branding"))?;
    s.put_branding(&p.actor(), &value, before.map(|b| b.audited()), branding.audited()).await?;
    ok(view(&p).await?)
}

/// Goes back to the default look.
pub(crate) async fn delete_branding(p: Principal) -> ApiResult {
    p.require("roles:write", "roles:read", Res::Instance)?;
    let s = p.db()?;
    let before = s.branding().await?.and_then(|b| serde_json::from_value::<Branding>(b.settings).ok());
    if !s.delete_branding(&p.actor(), before.unwrap_or_default().audited()).await? {
        return Err(Problem::not_found());
    }
    no_content()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn logo(kind: &str, bytes: &[u8]) -> Option<String> {
        Some(format!("data:image/{kind};base64,{}", STANDARD.encode(bytes)))
    }

    #[test]
    fn branding_is_checked_before_it_is_saved() {
        assert!(Branding::default().problems().is_empty());
        let good = Branding {
            name: Some(" Acme AI ".into()),
            logo: logo("png", b"\x89PNG\r\n\x1a\nrest"),
            primary_color: Some("#1a2B3c".into()),
        };
        assert!(good.problems().is_empty());
        assert_eq!(good.trimmed().name.as_deref(), Some("Acme AI"));
        let webp = Branding { logo: logo("webp", b"RIFF\0\0\0\0WEBPVP8 "), ..Default::default() };
        assert!(webp.problems().is_empty());

        let bad = |b: Branding| b.problems().join("; ");
        assert!(bad(Branding { name: Some("  ".into()), ..Default::default() }).contains("name"));
        assert!(bad(Branding { name: Some("x".repeat(61)), ..Default::default() }).contains("60"));
        assert!(bad(Branding { primary_color: Some("red".into()), ..Default::default() }).contains("#rrggbb"));
        assert!(bad(Branding { primary_color: Some("#12345g".into()), ..Default::default() }).contains("#rrggbb"));
        // No SVG: it can carry script.
        let svg = Some("data:image/svg+xml;base64,PHN2Zy8+".to_string());
        assert!(bad(Branding { logo: svg, ..Default::default() }).contains("PNG, JPEG or WebP"));
        assert!(bad(Branding { logo: logo("png", b"GIF89a"), ..Default::default() }).contains("not a PNG"));
        assert!(bad(Branding { logo: logo("jpeg", &[0xFF, 0xD8, 0xFF]), ..Default::default() }).is_empty());
        let big = [b"\x89PNG\r\n\x1a\n".as_slice(), &vec![0u8; LOGO_BYTES]].concat();
        assert!(bad(Branding { logo: logo("png", &big), ..Default::default() }).contains("256 KiB"));
        assert!(
            bad(Branding { logo: Some("data:image/png;base64,!!".into()), ..Default::default() }).contains("base64")
        );
    }

    #[test]
    fn the_audit_log_keeps_whether_there_is_a_logo_not_the_image() {
        let b = Branding { logo: logo("png", b"\x89PNG\r\n\x1a\n"), ..Default::default() };
        assert_eq!(b.audited()["logo"], "(image)");
    }
}
