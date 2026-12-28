//! Prompt templates: messages with `{{variable}}` places a request fills with `prompt_variables`,
//! and reading prompts written in the dotprompt format (`.prompt` files).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The roles a template message may have.
pub const ROLES: &[&str] = &["system", "developer", "user", "assistant"];

/// Request fields a prompt's `parameters` may not set: they are the request's own or the prompt's.
pub const RESERVED_PARAMETERS: &[&str] =
    &["model", "messages", "input", "prompt", "prompt_id", "prompt_variables", "prompt_version"];

/// One message of a template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PromptMessage {
    /// `system`, `developer`, `user` or `assistant`.
    pub role: String,
    /// Text, with `{{name}}` where a variable goes.
    pub content: String,
}

/// A prompt written in the configuration file, inline or in a dotprompt file.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PromptConfig {
    /// Letters, digits, `-` and `_`: what requests name as `prompt_id`.
    pub name: String,
    /// What it is for, for people.
    #[serde(default)]
    pub description: Option<String>,
    /// Its messages, with `{{name}}` where a variable goes.
    #[serde(default)]
    pub messages: Vec<PromptMessage>,
    /// The model used when a request names none.
    #[serde(default)]
    pub model: Option<String>,
    /// Defaults for the request, such as `temperature`; what a request sets itself wins.
    #[serde(default)]
    pub parameters: Map<String, Value>,
    /// A dotprompt file to read the prompt from instead, relative to the working directory.
    #[serde(default)]
    pub file: Option<String>,
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'
}

/// The pieces of a template: text, and the variables between them.
enum Piece<'a> {
    Text(&'a str),
    Var(&'a str),
}

fn pieces(text: &str) -> Result<Vec<Piece<'_>>, String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        out.push(Piece::Text(&rest[..start]));
        let after = &rest[start + 2..];
        let end = after.find("}}").ok_or_else(|| "a `{{` is never closed with `}}`".to_string())?;
        let name = after[..end].trim();
        let valid = name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(is_name_char)
            && name.len() <= 64;
        if !valid {
            return Err(format!(
                "`{{{{{}}}}}` is not a variable: only `{{{{name}}}}` is supported, a name being letters, digits, `_`, `-` and `.`",
                &after[..end]
            ));
        }
        out.push(Piece::Var(name));
        rest = &after[end + 2..];
    }
    out.push(Piece::Text(rest));
    Ok(out)
}

/// The variables a template uses, each once, in the order they first appear.
pub fn variables(text: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for p in pieces(text)? {
        if let Piece::Var(name) = p
            && !out.iter().any(|n| n == name)
        {
            out.push(name.to_string());
        }
    }
    Ok(out)
}

/// The variables a set of messages uses, each once.
pub fn message_variables(messages: &[PromptMessage]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for m in messages {
        for v in variables(&m.content)? {
            if !out.contains(&v) {
                out.push(v);
            }
        }
    }
    Ok(out)
}

/// A variable's value as text: a string as it is, anything else as JSON.
fn as_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Fills a template. Fails with the names of the variables it was not given.
pub fn render(text: &str, vars: &Map<String, Value>) -> Result<String, RenderError> {
    let mut out = String::with_capacity(text.len());
    let mut missing = Vec::new();
    for p in pieces(text).map_err(RenderError::Invalid)? {
        match p {
            Piece::Text(t) => out.push_str(t),
            Piece::Var(name) => match vars.get(name) {
                Some(v) => out.push_str(&as_text(v)),
                None => {
                    if !missing.iter().any(|m| m == name) {
                        missing.push(name.to_string());
                    }
                }
            },
        }
    }
    if missing.is_empty() { Ok(out) } else { Err(RenderError::Missing(missing)) }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    Invalid(String),
    Missing(Vec<String>),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RenderError::Invalid(why) => f.write_str(why),
            RenderError::Missing(names) => {
                let names: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
                write!(f, "the prompt needs `prompt_variables` {}", names.join(", "))
            }
        }
    }
}

/// Fills every message of a template.
pub fn render_messages(
    messages: &[PromptMessage],
    vars: &Map<String, Value>,
) -> Result<Vec<PromptMessage>, RenderError> {
    let mut out = Vec::with_capacity(messages.len());
    let mut missing: Vec<String> = Vec::new();
    for m in messages {
        match render(&m.content, vars) {
            Ok(content) => out.push(PromptMessage { role: m.role.clone(), content }),
            Err(RenderError::Missing(names)) => {
                for n in names {
                    if !missing.contains(&n) {
                        missing.push(n);
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }
    if missing.is_empty() { Ok(out) } else { Err(RenderError::Missing(missing)) }
}

/// What is wrong with a template, its model and its parameters, each said once.
pub fn template_problems(
    messages: &[PromptMessage],
    model: Option<&str>,
    parameters: &Map<String, Value>,
) -> Vec<String> {
    let mut out = Vec::new();
    if messages.is_empty() {
        out.push("`messages`: a prompt has at least one message".into());
    }
    if messages.len() > 100 {
        out.push("`messages`: at most 100".into());
    }
    for (i, m) in messages.iter().enumerate() {
        if !ROLES.contains(&m.role.as_str()) {
            out.push(format!("`messages[{i}].role` is one of {}", ROLES.join(", ")));
        }
        if m.content.len() > 200_000 {
            out.push(format!("`messages[{i}].content`: at most 200000 characters"));
        }
        if let Err(why) = variables(&m.content) {
            out.push(format!("`messages[{i}].content`: {why}"));
        }
    }
    if model.is_some_and(|m| m.trim().is_empty() || m.len() > 256) {
        out.push("`model`: a model's name, at most 256 characters".into());
    }
    for k in parameters.keys() {
        if RESERVED_PARAMETERS.contains(&k.as_str()) {
            out.push(format!("`parameters`: `{k}` cannot be set by a prompt"));
        }
    }
    if serde_json::to_vec(parameters).map_or(0, |b| b.len()) > 64 * 1024 {
        out.push("`parameters`: at most 64 KiB".into());
    }
    out
}

/// A prompt as read from a dotprompt file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DotPrompt {
    pub description: Option<String>,
    pub model: Option<String>,
    pub parameters: Map<String, Value>,
    pub messages: Vec<PromptMessage>,
}

/// Dotprompt's names for settings, as requests name them.
fn parameter_name(name: &str) -> String {
    match name {
        "maxOutputTokens" => "max_tokens".into(),
        "topP" => "top_p".into(),
        "topK" => "top_k".into(),
        "stopSequences" => "stop".into(),
        "frequencyPenalty" => "frequency_penalty".into(),
        "presencePenalty" => "presence_penalty".into(),
        other => other.into(),
    }
}

/// A `{{role "name"}}` marker at the start of `text`: the role and how long the marker is.
fn role_marker(text: &str) -> Option<(String, usize)> {
    let inner_end = text.find("}}")?;
    let inner = text[2..inner_end].trim();
    let arg = inner.strip_prefix("role")?.trim();
    let quoted = (arg.starts_with('"') && arg.ends_with('"')) || (arg.starts_with('\'') && arg.ends_with('\''));
    if !quoted || arg.len() < 2 {
        return None;
    }
    Some((arg[1..arg.len() - 1].to_string(), inner_end + 2))
}

/// Reads a dotprompt: optional YAML front matter between `---` lines (`model`, `config`,
/// `description`; the rest is ignored), then the template, whose `{{role "..."}}` markers start
/// messages. Text before the first marker is the user's. Only `{{name}}` variables are supported,
/// not Handlebars' blocks and helpers.
pub fn parse_dotprompt(src: &str) -> Result<DotPrompt, String> {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let mut out = DotPrompt::default();
    let body = match src.strip_prefix("---") {
        Some(rest) if rest.starts_with('\n') || rest.starts_with("\r\n") => {
            let end = rest.find("\n---").ok_or("the front matter is never closed with `---`")?;
            let front =
                crate::yaml::from_str(&rest[..end]).map_err(|e| format!("the front matter is not YAML: {e}"))?;
            if let Some(m) = front.get("model") {
                out.model = Some(m.as_str().ok_or("`model` is text")?.to_string());
            }
            if let Some(d) = front.get("description") {
                out.description = Some(d.as_str().ok_or("`description` is text")?.to_string());
            }
            if let Some(config) = front.get("config") {
                let config: Value = config.to_json();
                let Value::Object(config) = config else { return Err("`config` is a mapping".into()) };
                out.parameters = config.into_iter().map(|(k, v)| (parameter_name(&k), v)).collect();
            }
            let after = &rest[end + 4..];
            after.split_once('\n').map_or("", |(_, b)| b)
        }
        _ => src,
    };
    let mut role = "user".to_string();
    let mut current = String::new();
    let mut rest = body;
    let push = |role: &str, text: &str, out: &mut Vec<PromptMessage>| {
        let text = text.trim();
        if !text.is_empty() {
            out.push(PromptMessage { role: role.to_string(), content: text.to_string() });
        }
    };
    while let Some(at) = rest.find("{{") {
        if let Some((next, len)) = role_marker(&rest[at..]) {
            current.push_str(&rest[..at]);
            push(&role, &current, &mut out.messages);
            current.clear();
            role = next;
            rest = &rest[at + len..];
        } else {
            current.push_str(&rest[..at + 2]);
            rest = &rest[at + 2..];
        }
    }
    current.push_str(rest);
    push(&role, &current, &mut out.messages);
    if out.messages.is_empty() {
        return Err("it has no messages".into());
    }
    Ok(out)
}

/// Reads the dotprompt files the configuration names, filling in each prompt from its file.
pub(crate) fn load_files(prompts: &mut [PromptConfig]) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    for p in prompts.iter_mut() {
        let Some(path) = p.file.clone() else { continue };
        if !p.messages.is_empty() || p.model.is_some() || !p.parameters.is_empty() {
            errs.push(format!("prompts.{}: give either `file` or `messages`, `model` and `parameters`", p.name));
            continue;
        }
        let read = std::fs::read_to_string(&path).map_err(|e| e.to_string()).and_then(|src| parse_dotprompt(&src));
        match read {
            Ok(d) => {
                p.messages = d.messages;
                p.model = d.model;
                p.parameters = d.parameters;
                if p.description.is_none() {
                    p.description = d.description;
                }
            }
            Err(e) => errs.push(format!("prompts.{}: cannot read `{path}`: {e}", p.name)),
        }
    }
    if errs.is_empty() { Ok(()) } else { Err(errs) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn vars(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn templates_are_filled_and_what_is_missing_is_named() {
        let t = "Hello {{ name }}, about {{topic}}; {{name}} again. JSON stays: {\"a\": {\"b\": 1}}";
        assert_eq!(variables(t).unwrap(), vec!["name", "topic"]);
        assert_eq!(
            render(t, &vars(json!({"name": "Ana", "topic": 3, "extra": "ignored"}))).unwrap(),
            "Hello Ana, about 3; Ana again. JSON stays: {\"a\": {\"b\": 1}}"
        );
        assert_eq!(render(t, &vars(json!({"name": "Ana"}))), Err(RenderError::Missing(vec!["topic".into()])));
        // Objects are written as JSON.
        assert_eq!(render("{{x}}", &vars(json!({"x": {"k": [1]}}))).unwrap(), "{\"k\":[1]}");
        // A value is not read as a template itself.
        assert_eq!(render("{{x}}", &vars(json!({"x": "{{y}}"}))).unwrap(), "{{y}}");
        for bad in ["{{ unclosed", "{{#if x}}y{{/if}}", "{{}}", "{{a b}}", "{{1x}}"] {
            assert!(variables(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn templates_are_checked() {
        let m = |role: &str, content: &str| PromptMessage { role: role.into(), content: content.into() };
        assert!(template_problems(&[m("system", "Hi {{x}}")], Some("gpt"), &Map::new()).is_empty());
        let p = template_problems(&[m("tool", "{{#each}}")], Some(" "), &vars(json!({"messages": []})));
        assert_eq!(p.len(), 4, "{p:?}");
        assert_eq!(template_problems(&[], None, &Map::new()).len(), 1);
    }

    #[test]
    fn dotprompt_files_are_read() {
        let src = "---\nmodel: gpt-4o-mini\ndescription: Summaries\nconfig:\n  temperature: 0.2\n  maxOutputTokens: 300\ninput:\n  schema:\n    text: string\n---\n{{role \"system\"}}\nYou summarize.\n\n{{ role 'user' }}\nSummarize: {{text}}\n";
        let d = parse_dotprompt(src).unwrap();
        assert_eq!(d.model.as_deref(), Some("gpt-4o-mini"));
        assert_eq!(d.description.as_deref(), Some("Summaries"));
        assert_eq!(Value::Object(d.parameters.clone()), json!({"temperature": 0.2, "max_tokens": 300}));
        assert_eq!(
            d.messages,
            vec![
                PromptMessage { role: "system".into(), content: "You summarize.".into() },
                PromptMessage { role: "user".into(), content: "Summarize: {{text}}".into() },
            ]
        );
        // No front matter, no markers: one message from the user.
        let plain = parse_dotprompt("Translate {{text}}").unwrap();
        assert_eq!(plain.messages, vec![PromptMessage { role: "user".into(), content: "Translate {{text}}".into() }]);
        assert!(parse_dotprompt("---\nmodel: x\n").is_err());
        assert!(parse_dotprompt("---\nmodel: x\n---\n   ").is_err());
    }
}
