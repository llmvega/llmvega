//! `${env:NAME}` and `${env:NAME:-default}` substitution in YAML string values. Secret manager
//! references (`${secret:...}`) are checked and left in place: reading them needs the network,
//! which happens later (see [`crate::secret_managers`]).

use crate::yaml::Value;

/// Replaces environment references in every string of `doc`. Errors name the YAML path.
pub fn interpolate_env(doc: &mut Value, env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    walk(doc, "", env)
}

fn walk(v: &mut Value, path: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    match v {
        Value::String(s) => {
            if s.contains("${") {
                *s = substitute(s, env)
                    .map_err(|e| format!("{}: {e}", if path.is_empty() { "<root>" } else { path }))?;
            }
        }
        Value::Sequence(items) => {
            for (i, item) in items.iter_mut().enumerate() {
                walk(item, &format!("{path}[{i}]"), env)?;
            }
        }
        Value::Mapping(map) => {
            for (k, item) in map.iter_mut() {
                let key = k.clone();
                let child = if path.is_empty() { key } else { format!("{path}.{key}") };
                walk(item, &child, env)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn substitute(s: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after.find('}').ok_or_else(|| "unterminated `${` reference".to_string())?;
        let expr = &after[..end];
        if expr.starts_with("secret:") {
            crate::secret_managers::SecretRef::parse(expr)?;
            out.push_str(&rest[start..start + 2 + end + 1]);
            rest = &after[end + 1..];
            continue;
        }
        let Some(spec) = expr.strip_prefix("env:") else {
            return Err(format!(
                "unsupported reference `${{{expr}}}` (expected `${{env:NAME}}` or `${{secret:MANAGER:NAME}}`)"
            ));
        };
        let (name, default) = match spec.split_once(":-") {
            Some((n, d)) => (n, Some(d)),
            None => (spec, None),
        };
        match env(name).or_else(|| default.map(String::from)) {
            Some(val) => out.push_str(&val),
            None => return Err(format!("environment variable {name} is not set")),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(name: &str) -> Option<String> {
        (name == "A").then(|| "alpha".to_string())
    }

    #[test]
    fn substitutes_defaults_and_multiple_refs() {
        assert_eq!(substitute("x-${env:A}-${env:B:-beta}", &env).unwrap(), "x-alpha-beta");
        assert_eq!(substitute("plain", &env).unwrap(), "plain");
        assert_eq!(substitute("${env:B:-}", &env).unwrap(), "");
    }

    #[test]
    fn errors() {
        assert!(substitute("${env:B}", &env).unwrap_err().contains("B is not set"));
        assert!(substitute("${env:A", &env).is_err());
        assert!(substitute("${file:/etc/x}", &env).is_err());
    }

    #[test]
    fn secret_references_are_checked_and_kept_for_later() {
        assert_eq!(
            substitute("Bearer ${secret:vault:llm/openai#key} ${env:A}", &env).unwrap(),
            "Bearer ${secret:vault:llm/openai#key} alpha"
        );
        assert!(substitute("${secret:vault}", &env).unwrap_err().contains("MANAGER:NAME"));
    }
}
