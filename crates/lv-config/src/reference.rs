//! The configuration reference, written as Markdown from the configuration's JSON Schema, so that
//! it says what the code accepts. `guide/reference/configuration.md` is this function's output; a
//! test fails when the two differ.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde_json::Value;

/// The configuration reference as Markdown.
pub fn reference_markdown() -> String {
    let schema = serde_json::to_value(crate::schema()).unwrap_or_default();
    let defs = schema.get("$defs").cloned().unwrap_or(Value::Null);
    let mut out = String::from(
        "# Configuration reference\n\n\
         <!-- Written by `LV_UPDATE_REFERENCE=1 cargo test -p lv-config --test reference` from the code; do not edit. -->\n\n\
         Every setting `llmvega.yaml` accepts, with its type, its default and what it does. In any string,\n\
         `${env:NAME}` is replaced with an environment variable (`${env:NAME:-default}` when it may be unset),\n\
         and `${secret:MANAGER:NAME}` with a secret read from one of `secret_managers`. `llmvega check`\n\
         validates a file without starting the gateway or changing the database, and `llmvega config-schema` prints the JSON Schema\n\
         this page is written from, for editors that check YAML against one.\n\n\
         Fields marked *required* must be given whenever their section is. Unknown fields are refused.\n",
    );
    let mut queue: VecDeque<(String, String)> = VecDeque::new();
    let mut placed: BTreeMap<String, String> = BTreeMap::new();
    let mut sections = Vec::new();
    // The top level is a section of its own, so that each top-level key gets a table row.
    let top = render_object("Top level", &schema, &defs, &mut queue, &mut placed, "");
    while let Some((path, name)) = queue.pop_front() {
        if let Some(def) = defs.get(&name) {
            let section = render_object(&path, def, &defs, &mut queue, &mut placed, &path);
            sections.push((path, section));
        }
    }
    // Each section right after its parent's.
    sections.sort_by(|a, b| a.0.cmp(&b.0));
    for section in std::iter::once(top).chain(sections.into_iter().map(|(_, s)| s)) {
        out.push('\n');
        out.push_str(&section);
    }
    out
}

/// GitHub's heading anchor for `text`.
fn anchor(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            'a'..='z' | '0'..='9' | '-' | '_' => Some(c),
            'A'..='Z' => Some(c.to_ascii_lowercase()),
            ' ' => Some('-'),
            _ => None,
        })
        .collect()
}

fn def_name(v: &Value) -> Option<String> {
    v.get("$ref")?.as_str()?.strip_prefix("#/$defs/").map(str::to_string)
}

/// The `$ref` a field points at, looking through `Option` and lists.
fn referenced(v: &Value) -> Option<(String, &'static str)> {
    if let Some(name) = def_name(v) {
        return Some((name, ""));
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(name) = v.get(key).and_then(Value::as_array).and_then(|vs| vs.iter().find_map(def_name)) {
            return Some((name, ""));
        }
    }
    if let Some(items) = v.get("items") {
        return referenced(items).map(|(n, _)| (n, "[]"));
    }
    if let Some(values) = v.get("additionalProperties").filter(|a| a.is_object()) {
        return referenced(values).map(|(n, _)| (n, ".*"));
    }
    None
}

fn is_object_def(def: &Value) -> bool {
    def.get("properties").is_some()
}

fn enum_values(def: &Value) -> Option<Vec<(String, Option<String>)>> {
    if let Some(values) = def.get("enum").and_then(Value::as_array) {
        return Some(values.iter().map(|v| (v.as_str().unwrap_or_default().to_string(), None)).collect());
    }
    let variants = def.get("oneOf")?.as_array()?;
    let mut out = Vec::new();
    for v in variants {
        let description = v.get("description").and_then(Value::as_str).map(one_line);
        if let Some(c) = v.get("const").and_then(Value::as_str) {
            out.push((c.to_string(), description));
        } else {
            let values = v.get("enum").and_then(Value::as_array)?;
            out.extend(values.iter().map(|x| (x.as_str().unwrap_or_default().to_string(), description.clone())));
        }
    }
    Some(out)
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").replace('|', "\\|")
}

/// What a field's value is, in words.
fn type_of(v: &Value, defs: &Value, link: &dyn Fn(&str) -> Option<String>) -> String {
    if let Some(name) = def_name(v) {
        let def = &defs[&name];
        if is_object_def(def) {
            return match link(&name) {
                Some(target) => format!("[object](#{})", anchor(&target)),
                None => "object".into(),
            };
        }
        if let Some(values) = enum_values(def) {
            return values.iter().map(|(v, _)| format!("`{v}`")).collect::<Vec<_>>().join(", ");
        }
        return type_of(def, defs, link);
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(variants) = v.get(key).and_then(Value::as_array) {
            let parts: Vec<String> = variants
                .iter()
                .filter(|x| x.get("type").and_then(Value::as_str) != Some("null"))
                .map(|x| type_of(x, defs, link))
                .collect();
            return parts.join(" or ");
        }
    }
    let types: Vec<&str> = match v.get("type") {
        Some(Value::String(t)) => vec![t.as_str()],
        Some(Value::Array(ts)) => ts.iter().filter_map(Value::as_str).filter(|t| *t != "null").collect(),
        _ => vec![],
    };
    let words: Vec<String> = types
        .iter()
        .map(|t| match *t {
            "array" => match v.get("items") {
                Some(items) => format!("list of {}", type_of(items, defs, link)),
                None => "list".into(),
            },
            "object" => match v.get("additionalProperties") {
                Some(values) if values.is_object() => format!("map of {}", type_of(values, defs, link)),
                _ => "map".into(),
            },
            "integer" => "integer".into(),
            other => other.to_string(),
        })
        .collect();
    if words.is_empty() { "any".into() } else { words.join(" or ") }
}

fn default_of(v: &Value) -> String {
    match v.get("default") {
        None | Some(Value::Null) => String::new(),
        Some(Value::Object(m)) if !m.is_empty() => String::new(),
        Some(d) => {
            let text = d.to_string();
            if text.len() > 60 { String::new() } else { format!("`{text}`") }
        }
    }
}

fn render_object(
    title: &str,
    def: &Value,
    defs: &Value,
    queue: &mut VecDeque<(String, String)>,
    placed: &mut BTreeMap<String, String>,
    path: &str,
) -> String {
    let level = if path.is_empty() { 2 } else { 2 + path.matches('.').count().min(2) };
    let mut out =
        format!("{} {}\n\n", "#".repeat(level), if path.is_empty() { title.to_string() } else { format!("`{title}`") });
    if let Some(text) = def.get("description").and_then(Value::as_str)
        && !path.is_empty()
    {
        out.push_str(&one_line(text));
        out.push_str("\n\n");
    }
    let Some(properties) = def.get("properties").and_then(Value::as_object) else {
        return out;
    };
    let required: BTreeSet<&str> =
        def.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    out.push_str("| Field | Type | Default | Description |\n|---|---|---|---|\n");
    for (field, v) in properties {
        let field_path = if path.is_empty() { field.clone() } else { format!("{path}.{field}") };
        // Nested sections: each object type is described once, under the first field that uses it.
        let mut nested: Option<String> = None;
        if let Some((name, suffix)) = referenced(v)
            && is_object_def(&defs[&name])
        {
            let target = format!("{field_path}{suffix}");
            let place = placed.entry(name.clone()).or_insert_with(|| {
                queue.push_back((target.clone(), name.clone()));
                target.clone()
            });
            nested = Some(place.clone());
        }
        let link = |_: &str| nested.clone().map(|t| format!("`{t}`"));
        let mut description = v.get("description").and_then(Value::as_str).map(one_line).unwrap_or_default();
        if description.is_empty() {
            // A section's own words, for a field that has none.
            if let Some(text) = referenced(v).and_then(|(n, _)| defs[&n].get("description")?.as_str().map(one_line)) {
                description = text;
            }
        }
        let target_def = def_name(v)
            .or_else(|| v.get("anyOf").and_then(Value::as_array).and_then(|a| a.iter().find_map(def_name)))
            .map(|n| defs[&n].clone());
        if let Some(values) = target_def.as_ref().and_then(enum_values) {
            let explained: Vec<String> =
                values.iter().filter_map(|(value, text)| text.as_ref().map(|t| format!("`{value}`: {t}"))).collect();
            if !explained.is_empty() {
                if !description.is_empty() {
                    description.push(' ');
                }
                description.push_str(&explained.join(" "));
            }
        }
        let mut cell = format!("`{field}`");
        if required.contains(field.as_str()) {
            cell.push_str(" *required*");
        }
        out.push_str(&format!("| {cell} | {} | {} | {} |\n", type_of(v, defs, &link), default_of(v), description));
    }
    out
}
