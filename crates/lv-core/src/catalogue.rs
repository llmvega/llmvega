//! What the engine can tell about its models without calling them: a catalogue of the model groups
//! with their prices and capabilities, and the request each deployment would be sent for an input.

use std::collections::BTreeSet;

use lv_config::DeploymentMode;
use lv_providers::{Secret, Target};
use lv_router::ModelAccess;
use lv_types::{Conversation, TransformReport};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{Engine, request_ctx};

/// Shown in place of anything secret.
pub const HIDDEN: &str = "(hidden)";

/// One model as callers name it.
#[derive(Debug, Clone)]
pub struct CatalogueEntry {
    /// The name callers use; a wildcard group's ends or starts with `*`.
    pub name: String,
    pub mode: DeploymentMode,
    /// Providers behind it, each once.
    pub providers: Vec<String>,
    pub deployments: usize,
    /// The smallest limit among its deployments, from their settings or else their price entry.
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    /// What one million input and output tokens are charged at, for the cheapest priced deployment,
    /// with any discount and margin applied.
    pub input_per_million: Option<Decimal>,
    pub output_per_million: Option<Decimal>,
    /// What every priced deployment supports, such as `vision` or `function_calling`.
    pub supports: Vec<String>,
    pub tags: Vec<String>,
}

/// The request one deployment would be sent.
#[derive(Debug, Clone)]
pub struct RequestPreview {
    pub deployment: String,
    pub provider: String,
    pub model: String,
    /// The request, or why it could not be built.
    pub request: Result<PreviewRequest, String>,
}

#[derive(Debug, Clone)]
pub struct PreviewRequest {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
    /// Parts of the input the provider cannot take, left out.
    pub dropped: Vec<String>,
    /// Features provided another way, such as structured output through a forced tool call.
    pub emulated: Vec<String>,
}

/// Credentials that are names or places rather than secrets, kept as they are.
const PLAIN_CREDENTIALS: [&str; 6] = [
    "vertex_project",
    "vertex_project_default",
    "vertex_location",
    "account_id",
    "aws_region_name",
    "aws_profile_name",
];

/// Credentials a provider's credential source would add before calling, stood in for here.
const SOURCED_CREDENTIALS: [&str; 3] = ["access_token", "aws_access_key_id", "aws_secret_access_key"];

/// Headers whose values are never shown, whatever they hold.
fn secret_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "authorization" || name == "cookie" || name.starts_with("x-amz-") || lv_config::shown::secret_name(&name)
}

/// `target` with every secret replaced, so nothing built from it can carry one.
fn without_secrets(target: &Target, sourced: bool, needs_key: bool) -> Target {
    let mut t = target.clone();
    t.secrets = None;
    if t.api_key.is_some() || (needs_key && !sourced) {
        t.api_key = Some(Secret::new(HIDDEN));
    }
    for v in t.headers.values_mut() {
        *v = HIDDEN.into();
    }
    for (k, v) in t.credentials.iter_mut() {
        if !PLAIN_CREDENTIALS.contains(&k.as_str()) {
            *v = Secret::new(HIDDEN);
        }
    }
    if sourced {
        for k in SOURCED_CREDENTIALS {
            t.credentials.entry(k.into()).or_insert_with(|| Secret::new(HIDDEN));
        }
    }
    t
}

fn per_million(entry: &lv_pricing::PriceEntry, key: &str, discount: Decimal, margin: Decimal) -> Option<Decimal> {
    let price = entry.prices.get(key)?;
    Some((price * Decimal::from(1_000_000) * (Decimal::ONE - discount) * (Decimal::ONE + margin)).normalize())
}

impl Engine {
    /// Every model group callers can name (teams' own excepted), as a catalogue.
    pub fn catalogue(&self) -> Vec<CatalogueEntry> {
        let mut groups: Vec<(String, Vec<_>)> = Vec::new();
        for (group, dep) in self.router.grouped_deployments() {
            match groups.iter_mut().find(|(name, _)| *name == group) {
                Some((_, deps)) => deps.push(dep),
                None => groups.push((group, vec![dep])),
            }
        }
        groups
            .into_iter()
            .map(|(name, deps)| {
                let providers: BTreeSet<String> = deps.iter().map(|d| d.payload.target.provider.clone()).collect();
                let tags: BTreeSet<String> = deps.iter().flat_map(|d| d.info.tags.clone()).collect();
                let priced: Vec<_> = deps
                    .iter()
                    .filter(|d| d.payload.target.model != "*")
                    .filter_map(|d| {
                        let t = &d.payload.target;
                        Some((d, self.effective_price(&t.provider, &t.model, &d.payload.pricing)?))
                    })
                    .collect();
                let fractions = |provider: &str| self.charge_fractions(provider);
                let cheapest = priced
                    .iter()
                    .filter_map(|(d, e)| {
                        let (discount, margin) = fractions(&d.payload.target.provider);
                        Some((per_million(e, "input_cost_per_token", discount, margin)?, d, e))
                    })
                    .min_by_key(|(input, _, _)| *input);
                let output_per_million = cheapest.as_ref().and_then(|(_, d, e)| {
                    let (discount, margin) = fractions(&d.payload.target.provider);
                    per_million(e, "output_cost_per_token", discount, margin)
                });
                let mut supports: Option<BTreeSet<String>> = None;
                for (_, e) in &priced {
                    let these: BTreeSet<String> = e.supports.iter().cloned().collect();
                    supports = Some(match supports {
                        Some(s) => s.intersection(&these).cloned().collect(),
                        None => these,
                    });
                }
                let max_input_tokens = deps
                    .iter()
                    .filter_map(|d| {
                        d.info.max_input_tokens.or_else(|| {
                            priced.iter().find(|(p, _)| p.info.id == d.info.id).and_then(|(_, e)| e.max_input_tokens)
                        })
                    })
                    .min();
                let max_output_tokens = priced.iter().filter_map(|(_, e)| e.max_output_tokens).min();
                CatalogueEntry {
                    mode: deps[0].payload.mode,
                    providers: providers.into_iter().collect(),
                    deployments: deps.len(),
                    max_input_tokens,
                    max_output_tokens,
                    input_per_million: cheapest.as_ref().map(|(input, _, _)| *input),
                    output_per_million,
                    supports: supports.unwrap_or_default().into_iter().collect(),
                    tags: tags.into_iter().collect(),
                    name,
                }
            })
            .collect()
    }

    /// The request each deployment of `conv.model` would be sent for `conv`, built as a call
    /// would build it but without sending it, and with every credential replaced by
    /// [`HIDDEN`]. Credentials a provider fetches when it calls (a cloud role's token, say) are
    /// stood in for, and a request signed with them is shown with its signature hidden.
    pub fn preview_chat(&self, conv: &Conversation) -> Option<Vec<RequestPreview>> {
        let mut conv = conv.clone();
        // Routing hints are taken out before a call, so they are here too.
        let _ = request_ctx(&mut conv, &ModelAccess::default());
        let (deps, capture) = self.router.deployments_matching(&conv.model)?;
        Some(
            deps.iter()
                .map(|d| {
                    let p = &d.payload;
                    let mut target = p.target.clone();
                    if target.model == "*" {
                        target.model = capture.clone().unwrap_or_else(|| target.model.clone());
                    }
                    let shown = without_secrets(
                        &target,
                        p.adapter.credential_source().is_some(),
                        p.adapter.requires_credentials(),
                    );
                    let mut report = TransformReport::default();
                    let request = p
                        .adapter
                        .build_chat(&conv, &shown, &mut report)
                        .map(|req| PreviewRequest {
                            method: "POST",
                            url: lv_config::shown::url_shown(&req.url),
                            headers: req
                                .headers
                                .into_iter()
                                .map(|(k, v)| {
                                    let hide = secret_header(&k) || v.contains(HIDDEN);
                                    (k, if hide { HIDDEN.to_string() } else { v })
                                })
                                .collect(),
                            body: req.body,
                            dropped: report.dropped,
                            emulated: report.emulated,
                        })
                        .map_err(|e| e.message);
                    RequestPreview {
                        deployment: d.info.id.clone(),
                        provider: target.provider.clone(),
                        model: target.model.clone(),
                        request,
                    }
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_replaced_and_names_kept() {
        let mut t = Target { provider: "bedrock".into(), model: "m".into(), ..Default::default() };
        t.api_key = Some(Secret::new("sk-real"));
        t.headers.insert("x-org".into(), "org-1".into());
        t.credentials.insert("aws_secret_access_key".into(), Secret::new("real"));
        t.credentials.insert("aws_region_name".into(), Secret::new("eu-west-1"));
        let shown = without_secrets(&t, true, true);
        assert_eq!(shown.api_key.as_ref().unwrap().expose(), HIDDEN);
        assert_eq!(shown.headers["x-org"], HIDDEN);
        assert_eq!(shown.credential("aws_secret_access_key").unwrap(), HIDDEN);
        assert_eq!(shown.credential("aws_region_name").unwrap(), "eu-west-1");
        assert_eq!(shown.credential("access_token").unwrap(), HIDDEN);
        // A provider without a credential source gets no stand-ins it would never read.
        let plain = without_secrets(&Target::default(), false, false);
        assert!(plain.api_key.is_none() && plain.credentials.is_empty());
    }

    #[test]
    fn signing_and_key_headers_are_hidden() {
        for h in ["Authorization", "x-api-key", "api-key", "x-goog-api-key", "X-Amz-Security-Token", "x-amz-date"] {
            assert!(secret_header(h), "{h}");
        }
        for h in ["content-type", "anthropic-version", "accept"] {
            assert!(!secret_header(h), "{h}");
        }
    }
}
