//! The configuration file as it may be shown to an administrator: as written, so `${env:...}` and
//! `${secret:...}` references stay references, with every secret written into the file hidden.
//!
//! A value is treated as a secret when its field's name, or the name of any section it is inside,
//! has a word such as `key`, `secret`, `password` or `token` in it, or when it is under `headers`, `env` or
//! `credentials`. Such a value is shown only as its references, with their defaults hidden and with
//! a short word before them such as `Bearer `; anything else in it is hidden. Elsewhere, a URL's
//! password and any secret-named query parameter are hidden. This hides more than it needs to
//! rather than less: a field is hidden for having a secret-sounding name alone.

use crate::yaml::Value;
use serde_json::{Map, Value as Json};

pub const HIDDEN: &str = "(hidden)";

const SECRET_WORDS: &[&str] =
    &["key", "secret", "password", "passwd", "token", "pepper", "credential", "signature", "private", "dsn", "sas"];

/// Whether a field by this name holds a secret.
pub fn secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "headers" || name == "env" || SECRET_WORDS.iter().any(|w| name.contains(w))
}

/// `doc` as it may be shown.
pub fn shown(doc: &Value) -> Json {
    walk(doc, false)
}

fn walk(v: &Value, secret: bool) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Number(n) => serde_json::to_value(n).unwrap_or(Json::Null),
        Value::String(s) => Json::String(if secret { secret_text(s) } else { plain_text(s) }),
        Value::Sequence(items) => Json::Array(items.iter().map(|i| walk(i, secret)).collect()),
        Value::Mapping(map) => {
            let mut out = Map::new();
            for (k, item) in map {
                let key = k.clone();
                let inner = secret || secret_name(&key);
                out.insert(key, walk(item, inner));
            }
            Json::Object(out)
        }
    }
}

/// A secret's text: its references, each without a default, and short words around them.
fn secret_text(s: &str) -> String {
    if !s.contains("${") {
        return HIDDEN.into();
    }
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&literal(&rest[..start]));
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return HIDDEN.into();
        };
        let expr = &after[..end];
        match expr.split_once(":-") {
            Some((reference, _)) if reference.starts_with("env:") => {
                out.push_str(&format!("${{{reference}:-{HIDDEN}}}"));
            }
            _ => out.push_str(&format!("${{{expr}}}")),
        }
        rest = &after[end + 1..];
    }
    out.push_str(&literal(rest));
    out
}

/// Text written beside a reference in a secret: kept when it is a short word such as `Bearer `.
fn literal(text: &str) -> String {
    let word = text.len() <= 12 && text.chars().all(|c| c.is_ascii_alphabetic() || c == ' ' || c == '-');
    if word { text.to_string() } else { HIDDEN.into() }
}

/// `url` with its password and any secret-named query parameter hidden.
pub fn url_shown(url: &str) -> String {
    plain_text(url)
}

/// Text that is not a secret, apart from any password or token a URL in it carries.
fn plain_text(s: &str) -> String {
    let Some(scheme_end) = s.find("://") else {
        return s.to_string();
    };
    let authority_start = scheme_end + 3;
    let rest = &s[authority_start..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let mut out = s[..authority_start].to_string();
    match authority.rsplit_once('@') {
        Some((userinfo, host)) => {
            let user = userinfo.split_once(':').map_or(userinfo, |(user, _)| user);
            if userinfo.contains(':') {
                out.push_str(&format!("{user}:{HIDDEN}@{host}"));
            } else {
                out.push_str(&format!("{user}@{host}"));
            }
        }
        None => out.push_str(authority),
    }
    let tail = &rest[authority_end..];
    match tail.split_once('?') {
        Some((path, query)) => {
            let (query, fragment) = query.split_once('#').map_or((query, None), |(q, f)| (q, Some(f)));
            let pairs: Vec<String> = query
                .split('&')
                .map(|pair| match pair.split_once('=') {
                    Some((name, _)) if secret_name(name) || name.eq_ignore_ascii_case("sig") => {
                        format!("{name}={HIDDEN}")
                    }
                    _ => pair.to_string(),
                })
                .collect();
            out.push_str(path);
            out.push('?');
            out.push_str(&pairs.join("&"));
            if let Some(f) = fragment {
                out.push('#');
                out.push_str(f);
            }
        }
        None => out.push_str(tail),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(yaml: &str) -> Json {
        shown(&crate::yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn secrets_written_into_the_file_are_hidden_and_references_kept() {
        let out = show(
            r#"
auth:
  master_key: sk-literal-master-0123456789
  key_pepper: "${env:PEPPER}"
  session: {secure_cookie: true, idle_minutes: 30}
database: {url: "postgres://app:hunter2@db:5432/lv", max_connections: 10}
model_groups:
  - name: gpt
    deployments:
      - id: a
        api_key: "${secret:vault:openai}"
        api_base: "https://api.example.com/v1?api-key=abc&version=2"
        headers: {x-org: org-123, authorization: "Bearer ${env:ORG_TOKEN}"}
        credentials: {aws_region: us-east-1}
exports:
  destinations:
    - name: hook
      webhook: {url: "https://hooks.example.com/x", signing_secret: "${env:SIGN:-fallback-secret}"}
"#,
        );
        assert_eq!(out["auth"]["master_key"], HIDDEN);
        assert_eq!(out["auth"]["key_pepper"], "${env:PEPPER}");
        assert_eq!(out["auth"]["session"]["idle_minutes"], 30);
        assert_eq!(out["auth"]["session"]["secure_cookie"], true);
        assert_eq!(out["database"]["url"], "postgres://app:(hidden)@db:5432/lv");
        let d = &out["model_groups"][0]["deployments"][0];
        assert_eq!(d["api_key"], "${secret:vault:openai}");
        assert_eq!(d["api_base"], "https://api.example.com/v1?api-key=(hidden)&version=2");
        assert_eq!(d["headers"]["x-org"], HIDDEN);
        assert_eq!(d["headers"]["authorization"], "Bearer ${env:ORG_TOKEN}");
        // Everything in a credentials section is treated as secret, region included.
        assert_eq!(d["credentials"]["aws_region"], HIDDEN);
        assert_eq!(d["id"], "a");
        let hook = &out["exports"]["destinations"][0]["webhook"];
        assert_eq!(hook["url"], "https://hooks.example.com/x");
        assert_eq!(hook["signing_secret"], "${env:SIGN:-(hidden)}");
    }

    #[test]
    fn text_beside_a_reference_is_kept_only_when_it_is_a_short_word() {
        assert_eq!(secret_text("Basic ${env:B}"), "Basic ${env:B}");
        assert_eq!(secret_text("sk-0123456789abcdef${env:B}"), "(hidden)${env:B}");
        assert_eq!(secret_text("${env:A}:${env:B}"), "${env:A}(hidden)${env:B}");
        assert_eq!(secret_text("unterminated ${env:A"), HIDDEN);
    }

    #[test]
    fn urls_lose_only_their_password() {
        assert_eq!(plain_text("redis://user@cache:6379/0"), "redis://user@cache:6379/0");
        assert_eq!(plain_text("redis://:pw@cache:6379"), "redis://:(hidden)@cache:6379");
        assert_eq!(
            plain_text("https://x.blob.core.windows.net/c?sv=1&sig=abc#f"),
            "https://x.blob.core.windows.net/c?sv=1&sig=(hidden)#f"
        );
        assert_eq!(plain_text("plain words"), "plain words");
    }
}
