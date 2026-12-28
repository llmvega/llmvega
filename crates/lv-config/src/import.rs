//! Converting another gateway's configuration into ours, for `llmvega import`.
//!
//! The format read is the common `model_list` one: each entry names its group in `model_name`, its
//! deployment settings in a `*_params` mapping (`model: provider/name`, `api_key`, `rpm`, …) and
//! extra facts in `model_info`, beside `router_settings`, `general_settings` and a section of
//! library-wide `*_settings`. Values written `os.environ/NAME` become `${env:NAME}`.
//!
//! Nothing is dropped silently: whatever has no equivalent here is named in the notes, with what to
//! do instead. Secrets are never copied out of `environment_variables`; only their names are noted.

use crate::yaml::{Mapping, Value};

/// The converted configuration and what could not be carried over.
#[derive(Debug)]
pub struct Imported {
    pub yaml: String,
    pub notes: Vec<String>,
}

const STRATEGIES: &[(&str, &str)] = &[
    ("simple-shuffle", "simple-shuffle"),
    ("shuffle", "simple-shuffle"),
    ("round-robin", "round-robin"),
    ("least-busy", "least-busy"),
    ("latency-based-routing", "latency-based"),
    ("latency-based", "latency-based"),
    ("usage-based-routing", "usage-based"),
    ("usage-based-routing-v2", "usage-based"),
    ("usage-based", "usage-based"),
    ("cost-based-routing", "cost-based"),
    ("cost-based", "cost-based"),
];

/// Converts `src`. `known_provider` says whether a provider name is built in here.
pub fn import(src: &str, known_provider: &dyn Fn(&str) -> bool) -> Result<Imported, String> {
    let doc: Value = crate::yaml::from_str(src).map_err(|e| format!("not YAML: {e}"))?;
    let Value::Mapping(doc) = env_refs(doc) else {
        return Err("expected a mapping at the top level".into());
    };
    if doc.contains_key("model_groups") {
        return Err("this is already a LLMVega configuration (it has `model_groups`)".into());
    }
    let Some(Value::Sequence(list)) = doc.get("model_list") else {
        return Err("there is no `model_list` to convert".into());
    };
    let mut notes = Vec::new();
    let mut out = Mapping::new();
    let mut auth = Mapping::new();
    let mut routing = Mapping::new();

    // Library-wide settings first, so that the router's own take precedence.
    for (key, value) in &doc {
        let name = key.as_str();
        if name.ends_with("_settings") && name != "router_settings" && name != "general_settings" {
            settings(name, value, &mut routing, &mut notes, false);
        }
    }
    if let Some(value) = doc.get("router_settings") {
        if let Some(url) = redis_url(value) {
            out.insert("redis", map([("url", url)]));
        }
        settings("router_settings", value, &mut routing, &mut notes, true);
    }
    if let Some(Value::Mapping(general)) = doc.get("general_settings") {
        for (key, value) in general {
            match key.as_str() {
                "master_key" => {
                    auth.insert("master_key", value.clone());
                }
                "database_url" => {
                    out.insert("database", map([("url", value.clone())]));
                }
                other => notes.push(format!(
                    "general_settings.{other}: not converted; see the configuration reference for an equivalent"
                )),
            }
        }
    }
    if let Some(Value::Mapping(vars)) = doc.get("environment_variables") {
        let names: Vec<&str> = vars.keys().collect();
        notes.push(format!(
            "environment_variables: not copied (they may be secrets); set {} in the environment instead",
            names.join(", ")
        ));
    }
    for key in doc.keys() {
        if !matches!(key, "model_list" | "environment_variables") && !key.ends_with("_settings") {
            notes.push(format!("{key}: not converted"));
        }
    }

    // Groups keep the order their first deployment appears in.
    let mut groups: Vec<(String, Mapping, Vec<Value>)> = Vec::new();
    for (i, entry) in list.iter().enumerate() {
        let Value::Mapping(entry) = entry else {
            notes.push(format!("model_list[{i}]: not a mapping; skipped"));
            continue;
        };
        let Some(name) = entry.get("model_name").and_then(scalar) else {
            notes.push(format!("model_list[{i}]: no `model_name`; skipped"));
            continue;
        };
        let at = format!("model_list[{i}] ({name})");
        let mut group_extra = Mapping::new();
        let Some(dep) = deployment(&at, entry, &mut group_extra, known_provider, &mut notes) else { continue };
        match groups.iter_mut().find(|(n, _, _)| *n == name) {
            Some((_, extra, deps)) => {
                merge_access_groups(extra, group_extra);
                deps.push(Value::Mapping(dep));
            }
            None => groups.push((name, group_extra, vec![Value::Mapping(dep)])),
        }
    }
    if groups.is_empty() {
        return Err("no `model_list` entry could be converted".into());
    }

    if !auth.contains_key("master_key") {
        auth.insert("master_key", "${env:LLMVEGA_MASTER_KEY}".into());
        notes.push("auth.master_key: none was set, so it is read from LLMVEGA_MASTER_KEY".into());
    }
    if out.contains_key("database") {
        auth.insert("key_pepper", "${env:LLMVEGA_KEY_PEPPER}".into());
        notes.push(
            "auth.key_pepper: keys are stored hashed with it when there is a database; set LLMVEGA_KEY_PEPPER \
             to a long random secret and keep it"
                .into(),
        );
    }
    let mut ordered = Mapping::new();
    ordered.insert("auth", Value::Mapping(auth));
    for key in ["database", "redis"] {
        if let Some(v) = out.remove(key) {
            ordered.insert(key, v);
        }
    }
    if !routing.is_empty() {
        ordered.insert("routing", Value::Mapping(routing));
    }
    let groups = groups
        .into_iter()
        .map(|(name, extra, deps)| {
            let mut g = Mapping::new();
            g.insert("name", name.into());
            g.extend(extra);
            g.insert("deployments", Value::Sequence(deps));
            Value::Mapping(g)
        })
        .collect();
    ordered.insert("model_groups", Value::Sequence(groups));
    let body = crate::yaml::to_string(&Value::Mapping(ordered))?;
    let yaml = format!("# Converted by `llmvega import`. Check it with `llmvega check`.\n{body}");
    Ok(Imported { yaml, notes })
}

fn map<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    Value::Mapping(pairs.into_iter().collect())
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// `os.environ/NAME` → `${env:NAME}`, everywhere.
fn env_refs(v: Value) -> Value {
    match v {
        Value::String(s) => match s.strip_prefix("os.environ/") {
            Some(name) => Value::String(format!("${{env:{name}}}")),
            None => Value::String(s),
        },
        Value::Sequence(items) => Value::Sequence(items.into_iter().map(env_refs).collect()),
        Value::Mapping(m) => Value::Mapping(m.into_iter().map(|(k, v)| (k, env_refs(v))).collect()),
        other => other,
    }
}

fn millis(v: &Value) -> Option<Value> {
    v.as_f64().filter(|s| *s >= 0.0).map(|s| Value::from((s * 1000.0).round() as u64))
}

/// `[{a: [b]}, …]` or `{a: [b]}` → `{a: [b]}`.
fn fallbacks(v: &Value) -> Option<Value> {
    let mut out = Mapping::new();
    match v {
        Value::Mapping(m) => out.extend(m.clone()),
        Value::Sequence(items) => {
            for item in items {
                let Value::Mapping(m) = item else { return None };
                out.extend(m.clone());
            }
        }
        _ => return None,
    }
    Some(Value::Mapping(out))
}

fn redis_url(settings: &Value) -> Option<Value> {
    if let Some(url) = settings.get("redis_url") {
        return Some(url.clone());
    }
    let host = settings.get("redis_host").and_then(scalar)?;
    let port = settings.get("redis_port").and_then(scalar).unwrap_or_else(|| "6379".into());
    let auth = settings.get("redis_password").and_then(scalar).map(|p| format!(":{p}@")).unwrap_or_default();
    Some(Value::String(format!("redis://{auth}{host}:{port}")))
}

fn settings(section: &str, value: &Value, routing: &mut Mapping, notes: &mut Vec<String>, router: bool) {
    let Value::Mapping(m) = value else {
        notes.push(format!("{section}: not a mapping; skipped"));
        return;
    };
    for (key, v) in m {
        let key = key.as_str();
        let mut set = |name: &str, value: Option<Value>| match value {
            Some(value) => {
                routing.insert(name, value);
            }
            None => notes.push(format!("{section}.{key}: not understood; skipped")),
        };
        match key {
            "routing_strategy" if router => set(
                "strategy",
                v.as_str().and_then(|s| STRATEGIES.iter().find(|(k, _)| *k == s)).map(|(_, ours)| (*ours).into()),
            ),
            "num_retries" => set("num_retries", v.as_u64().map(Value::from)),
            "timeout" | "request_timeout" => set("timeout_ms", millis(v)),
            "stream_timeout" => set("stream_timeout_ms", millis(v)),
            "retry_after" => set("retry_backoff_ms", millis(v)),
            "allowed_fails" => set("allowed_fails", v.as_u64().map(Value::from)),
            "cooldown_time" => set("cooldown_secs", v.as_f64().map(Value::from)),
            "fallbacks" | "context_window_fallbacks" | "content_policy_fallbacks" => set(key, fallbacks(v)),
            "default_fallbacks" => set(key, v.as_sequence().map(|s| Value::Sequence(s.clone()))),
            "max_fallbacks" => set(key, v.as_u64().map(Value::from)),
            "enable_tag_filtering" => set(key, v.as_bool().map(Value::from)),
            "redis_url" | "redis_host" | "redis_port" | "redis_password" if router => {}
            "drop_params" | "modify_params" => notes.push(format!(
                "{section}.{key}: not converted; the gateway translates parameters per provider and reports what it drops"
            )),
            "cache" | "cache_params" => {
                notes.push(format!("{section}.{key}: not converted; set the `cache` section by hand"))
            }
            k if k.contains("callback") => notes.push(format!(
                "{section}.{key}: not converted; logging integrations are `exports` destinations here"
            )),
            other => notes.push(format!("{section}.{other}: not converted")),
        }
    }
}

const CREDENTIALS: &[&str] = &[
    "aws_access_key_id",
    "aws_secret_access_key",
    "aws_session_token",
    "aws_profile_name",
    "aws_role_name",
    "aws_session_name",
    "aws_web_identity_token",
    "aws_sts_endpoint",
    "vertex_project",
    "vertex_credentials",
];

fn deployment(
    at: &str,
    entry: &Mapping,
    group: &mut Mapping,
    known_provider: &dyn Fn(&str) -> bool,
    notes: &mut Vec<String>,
) -> Option<Mapping> {
    let params = entry.iter().find(|(k, v)| k.ends_with("_params") && v.is_mapping()).and_then(|(_, v)| v.as_mapping());
    let Some(params) = params else {
        notes.push(format!("{at}: no `*_params` mapping with the deployment's settings; skipped"));
        return None;
    };
    let mut dep = Mapping::new();
    let mut credentials = Mapping::new();
    let mut prices = Mapping::new();
    let mut headers = Mapping::new();
    let model = params.get("model").and_then(scalar);
    let provider = params.get("custom_llm_provider").and_then(scalar);
    let (provider, model) = match (provider, model) {
        (Some(p), Some(m)) => {
            let m = m.strip_prefix(&format!("{p}/")).map(str::to_string).unwrap_or(m);
            (p, m)
        }
        (None, Some(m)) => match m.split_once('/') {
            Some((p, rest)) => (p.to_string(), rest.to_string()),
            None => ("openai".to_string(), m),
        },
        (_, None) => {
            notes.push(format!("{at}: no `model`; skipped"));
            return None;
        }
    };
    if !known_provider(&provider) {
        notes.push(format!(
            "{at}: provider `{provider}` is not built in; add it to providers.toml or point this at another"
        ));
    }
    if let Some(id) = entry.get("model_info").and_then(|i| i.get("id")).and_then(scalar) {
        dep.insert("id", id.into());
    }
    dep.insert("provider", provider.into());
    dep.insert("model", model.into());
    for (key, v) in params {
        let key = key.as_str();
        match key {
            "model" | "custom_llm_provider" => {}
            "api_key" | "api_base" | "api_version" | "rpm" | "tpm" | "order" | "weight" | "tags" => {
                dep.insert(key, v.clone());
            }
            "base_url" => {
                dep.insert("api_base", v.clone());
            }
            "max_parallel_requests" => {
                dep.insert("max_parallel", v.clone());
            }
            "timeout" | "stream_timeout" => match millis(v) {
                Some(ms) => {
                    dep.insert(format!("{key}_ms"), ms);
                }
                None => notes.push(format!("{at}: `{key}` is not a number of seconds; skipped")),
            },
            "region_name" | "aws_region_name" | "vertex_location" => {
                dep.insert("region", v.clone());
            }
            "headers" | "extra_headers" => {
                if let Value::Mapping(h) = v {
                    headers.extend(h.clone());
                }
            }
            k if CREDENTIALS.contains(&k) => {
                let text = match v {
                    Value::Mapping(_) | Value::Sequence(_) => {
                        serde_json::to_string(&serde_json::to_value(v).unwrap_or_default()).unwrap_or_default()
                    }
                    other => scalar(other).unwrap_or_default(),
                };
                let name = if k == "aws_web_identity_token" { "aws_web_identity_token_file" } else { k };
                credentials.insert(name, text.into());
            }
            k if k.contains("_cost_per_") => {
                prices.insert(key, v.clone());
            }
            other => notes.push(format!(
                "{at}: `{other}` not converted; per-deployment request defaults are not supported, so send it with the request"
            )),
        }
    }
    if let Some(Value::Mapping(info)) = entry.get("model_info") {
        for (key, v) in info {
            let key = key.as_str();
            match key {
                "id" => {}
                "base_model" | "max_input_tokens" => {
                    dep.insert(key, v.clone());
                }
                "mode" => match v.as_str() {
                    Some(m @ ("chat" | "embedding" | "rerank")) => {
                        dep.insert("mode", m.into());
                    }
                    Some("completion") => {}
                    _ => notes.push(format!(
                        "{at}: mode `{}` kept as chat; the mode only chooses how the deployment's health is checked",
                        scalar(v).unwrap_or_default()
                    )),
                },
                "access_groups" => {
                    group.insert("access_groups", v.clone());
                }
                "description" => {
                    group.insert("description", v.clone());
                }
                k if k.contains("_cost_per_") => {
                    prices.insert(key, v.clone());
                }
                other => notes.push(format!("{at}: model_info.{other} not converted")),
            }
        }
    }
    for (key, v) in entry {
        let key = key.as_str();
        if key != "model_name" && key != "model_info" && !key.ends_with("_params") {
            notes.push(format!("{at}: `{key}` not converted ({})", scalar(v).unwrap_or_else(|| "…".into())));
        }
    }
    for (name, m) in [("headers", headers), ("credentials", credentials), ("prices", prices)] {
        if !m.is_empty() {
            dep.insert(name, Value::Mapping(m));
        }
    }
    Some(dep)
}

fn merge_access_groups(into: &mut Mapping, from: Mapping) {
    for (k, v) in from {
        match (into.get_mut(&k), v) {
            (Some(Value::Sequence(have)), Value::Sequence(more)) => {
                for item in more {
                    if !have.contains(&item) {
                        have.push(item);
                    }
                }
            }
            (None, v) => {
                into.insert(k, v);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    const OTHER: &str = r#"
model_list:
  - model_name: gpt-4o
    some_params:
      model: openai/gpt-4o
      api_key: os.environ/OPENAI_API_KEY
      rpm: 600
      timeout: 30
      temperature: 0.2
    model_info:
      id: oa-1
      access_groups: [beta]
  - model_name: gpt-4o
    some_params:
      model: azure/my-gpt4o
      api_base: https://example.openai.azure.com
      api_key: os.environ/AZURE_KEY
      api_version: "2024-10-21"
      input_cost_per_token: 0.0000025
    model_info:
      base_model: azure/gpt-4o
      access_groups: [beta, prod]
  - model_name: claude
    some_params:
      model: bedrock/anthropic.claude-3-5-sonnet
      aws_region_name: us-east-1
      aws_access_key_id: os.environ/AWS_ACCESS_KEY_ID
      aws_secret_access_key: os.environ/AWS_SECRET_ACCESS_KEY
  - model_name: embed
    some_params: {model: text-embedding-3-small}
    model_info: {mode: embedding}
  - model_name: odd
    some_params: {model: nowhere/x}
router_settings:
  routing_strategy: latency-based-routing
  num_retries: 3
  timeout: 45
  fallbacks: [{gpt-4o: [claude]}]
  redis_host: localhost
  redis_port: 6380
  cooldown_time: 30
library_settings:
  drop_params: true
  success_callback: [somewhere]
  num_retries: 1
general_settings:
  master_key: os.environ/MASTER
  database_url: postgres://db/llmvega
  alerting: [slack]
environment_variables:
  SECRET_THING: hunter2
"#;

    fn env(_: &str) -> Option<String> {
        Some("sk-0123456789abcdef0123456789abcdef".into())
    }

    fn known(p: &str) -> bool {
        ["openai", "azure", "bedrock"].contains(&p)
    }

    #[test]
    fn a_model_list_config_converts_into_one_that_loads() {
        let out = import(OTHER, &known).unwrap();
        let cfg = Config::from_yaml(&out.yaml, &env).unwrap();
        let names: Vec<&str> = cfg.model_groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["gpt-4o", "claude", "embed", "odd"]);
        let gpt = &cfg.model_groups[0];
        assert_eq!(gpt.deployments.len(), 2);
        assert_eq!(gpt.access_groups, ["beta", "prod"]);
        let oa = &gpt.deployments[0];
        assert_eq!((oa.id.as_deref(), oa.provider.as_str(), oa.model.as_str()), (Some("oa-1"), "openai", "gpt-4o"));
        assert_eq!((oa.rpm, oa.timeout_ms), (Some(600), Some(30_000)));
        let az = &gpt.deployments[1];
        assert_eq!((az.provider.as_str(), az.base_model.as_deref()), ("azure", Some("azure/gpt-4o")));
        assert!(az.prices.contains_key("input_cost_per_token"));
        let br = &cfg.model_groups[1].deployments[0];
        assert_eq!(br.region.as_deref(), Some("us-east-1"));
        assert!(br.credentials.contains_key("aws_secret_access_key"));
        assert_eq!(cfg.model_groups[2].deployments[0].provider, "openai");
        assert_eq!(cfg.routing.strategy, crate::Strategy::LatencyBased);
        assert_eq!((cfg.routing.num_retries, cfg.routing.timeout_ms), (3, 45_000));
        assert_eq!(cfg.routing.fallbacks["gpt-4o"], ["claude"]);
        assert_eq!(cfg.database.as_ref().unwrap().url, "postgres://db/llmvega");
        assert_eq!(cfg.redis.as_ref().unwrap().url, "redis://localhost:6380");
        assert!(out.yaml.contains("${env:LLMVEGA_KEY_PEPPER}"));
    }

    #[test]
    fn secrets_become_references_and_are_never_copied() {
        let out = import(OTHER, &known).unwrap();
        assert!(out.yaml.contains("${env:OPENAI_API_KEY}"));
        assert!(out.yaml.contains("${env:MASTER}"));
        assert!(!out.yaml.contains("os.environ"));
        assert!(!out.yaml.contains("hunter2"));
        assert!(out.notes.iter().any(|n| n.contains("SECRET_THING") && !n.contains("hunter2")));
    }

    #[test]
    fn whatever_has_no_equivalent_is_named() {
        let notes = import(OTHER, &known).unwrap().notes;
        for expected in [
            "`temperature` not converted",
            "provider `nowhere` is not built in",
            "library_settings.drop_params",
            "library_settings.success_callback",
            "general_settings.alerting",
        ] {
            assert!(notes.iter().any(|n| n.contains(expected)), "no note containing {expected:?} in {notes:#?}");
        }
    }

    #[test]
    fn the_router_settings_win_over_the_library_wide_ones() {
        let out = import(OTHER, &known).unwrap();
        let cfg = Config::from_yaml(&out.yaml, &env).unwrap();
        assert_eq!(cfg.routing.num_retries, 3);
    }

    #[test]
    fn a_missing_master_key_is_read_from_the_environment() {
        let out = import("model_list: [{model_name: a, x_params: {model: openai/a}}]", &known).unwrap();
        assert!(out.yaml.contains("${env:LLMVEGA_MASTER_KEY}"));
        assert!(out.notes.iter().any(|n| n.contains("LLMVEGA_MASTER_KEY")));
    }

    #[test]
    fn what_cannot_be_converted_is_refused() {
        assert!(import("model_groups: []", &known).unwrap_err().contains("already"));
        assert!(import("foo: 1", &known).unwrap_err().contains("model_list"));
        assert!(import("model_list: [{model_name: a}]", &known).unwrap_err().contains("no `model_list` entry"));
    }
}
