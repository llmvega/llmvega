//! Prompts on requests: a chat completion or a response that names `prompt_id` gets that prompt's
//! messages, filled with its `prompt_variables`, before its own; the prompt's model when it names
//! none; and the prompt's parameters where it sets none itself. Runs inside metering and outside
//! plugins and guardrails, which see the request as the prompt made it.

use std::sync::Arc;

use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::{HeaderValue, header},
    middleware::Next,
    response::Response,
};
use lv_config::prompt::{PromptConfig, PromptMessage, RenderError, render_messages};
use lv_types::{ErrorKind, LvError};
use serde_json::{Map, Value, json};

use crate::{AppState, AuthContext, metering::Kind};

/// A prompt as a request gets it: a stored version, or one from the configuration file.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PromptDef {
    pub name: String,
    pub description: Option<String>,
    /// `None` for the configuration file's, which has no versions.
    pub version: Option<i32>,
    pub messages: Vec<PromptMessage>,
    pub model: Option<String>,
    pub parameters: Map<String, Value>,
}

impl PromptDef {
    pub(crate) fn from_file(p: &PromptConfig) -> Self {
        Self {
            name: p.name.clone(),
            description: p.description.clone(),
            version: None,
            messages: p.messages.clone(),
            model: p.model.clone(),
            parameters: p.parameters.clone(),
        }
    }

    pub(crate) fn from_stored(name: &str, v: &lv_store::PromptVersion) -> Self {
        Self {
            name: name.to_string(),
            description: None,
            version: Some(v.version),
            messages: v.messages.clone(),
            model: v.model.clone(),
            parameters: v.parameters.clone(),
        }
    }

    /// How a response names it: `name` or `name@version`.
    fn label(&self) -> String {
        match self.version {
            Some(v) => format!("{}@{v}", self.name),
            None => self.name.clone(),
        }
    }
}

/// What a request asks for.
struct Asked {
    name: String,
    version: Option<i32>,
    variables: Map<String, Value>,
}

fn asked(raw: &mut Map<String, Value>) -> Result<Option<Asked>, LvError> {
    let id = raw.remove("prompt_id");
    let vars = raw.remove("prompt_variables");
    let version = raw.remove("prompt_version");
    let Some(id) = id.filter(|v| !v.is_null()) else {
        if vars.is_some_and(|v| !v.is_null()) || version.is_some_and(|v| !v.is_null()) {
            return Err(LvError::bad_request("`prompt_variables` and `prompt_version` go with a `prompt_id`"));
        }
        return Ok(None);
    };
    let name =
        id.as_str().filter(|s| !s.is_empty()).ok_or_else(|| LvError::bad_request("`prompt_id` is a prompt's name"))?;
    let variables = match vars {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m,
        Some(_) => return Err(LvError::bad_request("`prompt_variables` is an object of names and values")),
    };
    let version = match version {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                .filter(|n| *n > 0 && *n <= i32::MAX as i64)
                .ok_or_else(|| LvError::bad_request("`prompt_version` is a version number"))? as i32,
        ),
    };
    Ok(Some(Asked { name: name.to_string(), version, variables }))
}

/// The prompt a caller may use by that name: its team's, its organization's, a shared one, or
/// the configuration file's.
pub(crate) async fn find(
    state: &AppState,
    auth: &AuthContext,
    name: &str,
    version: Option<i32>,
) -> Result<PromptDef, LvError> {
    let not_found = || LvError::new(ErrorKind::NotFound, format!("no prompt `{name}` is available to this key"));
    if let Some(store) = &state.store {
        let found = store
            .find_prompt(name, auth.team_id, auth.organization_id, version)
            .await
            .map_err(|e| LvError::internal(format!("cannot read prompts: {e}")))?;
        if let Some((prompt, v)) = found {
            return Ok(PromptDef::from_stored(&prompt.name, &v));
        }
    }
    match state.prompts.iter().find(|p| p.name == name) {
        Some(p) if version.is_none_or(|v| v == 1) => Ok(p.clone()),
        Some(_) => Err(LvError::new(
            ErrorKind::NotFound,
            format!("prompt `{name}` is in the configuration file, which has only its one version"),
        )),
        None => Err(not_found()),
    }
}

fn as_wire(m: &PromptMessage) -> Value {
    json!({"role": m.role, "content": m.content})
}

/// Puts a filled prompt into a request body of the given kind.
pub(crate) fn apply(
    kind: Kind,
    raw: &mut Map<String, Value>,
    prompt: &PromptDef,
    filled: &[PromptMessage],
) -> Result<(), LvError> {
    let ours: Vec<Value> = filled.iter().map(as_wire).collect();
    match kind {
        Kind::Chat => {
            let theirs = match raw.remove("messages") {
                None | Some(Value::Null) => vec![],
                Some(Value::Array(a)) => a,
                Some(_) => return Err(LvError::bad_request("`messages` is an array")),
            };
            raw.insert("messages".into(), Value::Array(ours.into_iter().chain(theirs).collect()));
        }
        Kind::Responses => {
            let theirs = match raw.remove("input") {
                None | Some(Value::Null) => vec![],
                Some(Value::String(s)) => vec![json!({"role": "user", "content": s})],
                Some(Value::Array(a)) => a,
                Some(_) => return Err(LvError::bad_request("`input` is text or an array")),
            };
            raw.insert("input".into(), Value::Array(ours.into_iter().chain(theirs).collect()));
        }
        _ => return Err(LvError::bad_request("`prompt_id` is for chat completions and responses")),
    }
    if let Some(model) = &prompt.model
        && raw.get("model").is_none_or(Value::is_null)
    {
        raw.insert("model".into(), Value::String(model.clone()));
    }
    for (k, v) in &prompt.parameters {
        if raw.get(k).is_none_or(Value::is_null) {
            raw.insert(k.clone(), v.clone());
        }
    }
    Ok(())
}

/// Fills a prompt's messages, or says which variables are missing.
pub(crate) fn fill(prompt: &PromptDef, variables: &Map<String, Value>) -> Result<Vec<PromptMessage>, LvError> {
    render_messages(&prompt.messages, variables).map_err(|e| match e {
        RenderError::Missing(_) => LvError::bad_request(format!("prompt `{}`: {e}", prompt.name)),
        RenderError::Invalid(why) => LvError::internal(format!("prompt `{}` cannot be filled: {why}", prompt.name)),
    })
}

/// The middleware.
pub(crate) async fn layer(State(state): State<Arc<AppState>>, request: Request, next: Next) -> Response {
    let Some(kind) = Kind::of(request.method(), request.uri().path()) else {
        return next.run(request).await;
    };
    if !matches!(kind, Kind::Chat | Kind::Responses) {
        return next.run(request).await;
    }
    let json_body = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/json"));
    let Some(auth) = request.extensions().get::<Arc<AuthContext>>().cloned() else {
        return next.run(request).await;
    };
    if !json_body {
        return next.run(request).await;
    }
    let (mut parts, bytes) = match crate::body::read(request).await {
        Ok(read) => read,
        Err(refused) => return *refused,
    };
    // Cheaply passes over the requests that name no prompt.
    if memchr_prompt_id(&bytes).is_none() {
        return next.run(Request::from_parts(parts, Body::from(bytes))).await;
    }
    let Ok(Value::Object(mut raw)) = serde_json::from_slice::<Value>(&bytes) else {
        return next.run(Request::from_parts(parts, Body::from(bytes))).await;
    };
    let format = crate::guardrails::format_of(kind);
    let refuse = |e: LvError| crate::guardrails::error_response(format, &e);
    let asked = match asked(&mut raw) {
        Ok(Some(a)) => a,
        Ok(None) => return next.run(Request::from_parts(parts, Body::from(bytes))).await,
        Err(e) => return refuse(e),
    };
    let prompt = match find(&state, &auth, &asked.name, asked.version).await {
        Ok(p) => p,
        Err(e) => return refuse(e),
    };
    let filled = match fill(&prompt, &asked.variables) {
        Ok(f) => f,
        Err(e) => return refuse(e),
    };
    if let Err(e) = apply(kind, &mut raw, &prompt, &filled) {
        return refuse(e);
    }
    let body = Bytes::from(serde_json::to_vec(&Value::Object(raw)).unwrap_or_default());
    parts.headers.remove(header::CONTENT_LENGTH);
    let mut response = next.run(Request::from_parts(parts, Body::from(body))).await;
    if let Ok(v) = HeaderValue::from_str(&prompt.label()) {
        response.headers_mut().insert("x-llmvega-prompt", v);
    }
    response
}

/// Where `"prompt_id"` appears in a body, if it does.
fn memchr_prompt_id(bytes: &[u8]) -> Option<usize> {
    const NEEDLE: &[u8] = b"\"prompt_id\"";
    bytes.windows(NEEDLE.len()).position(|w| w == NEEDLE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    fn def() -> PromptDef {
        PromptDef {
            name: "support".into(),
            description: None,
            version: Some(2),
            messages: vec![PromptMessage { role: "system".into(), content: "Help with {{product}}.".into() }],
            model: Some("small".into()),
            parameters: obj(json!({"temperature": 0.1, "max_tokens": 50})),
        }
    }

    #[test]
    fn a_prompt_goes_before_the_requests_own_messages_and_fills_only_what_it_left_out() {
        let mut raw = obj(json!({
            "prompt_id": "support", "prompt_variables": {"product": "LLMVega"}, "prompt_version": "2",
            "messages": [{"role": "user", "content": "hi"}], "temperature": 0.9,
        }));
        let a = asked(&mut raw).unwrap().unwrap();
        assert_eq!((a.name.as_str(), a.version), ("support", Some(2)));
        let filled = fill(&def(), &a.variables).unwrap();
        apply(Kind::Chat, &mut raw, &def(), &filled).unwrap();
        assert_eq!(
            Value::Object(raw),
            json!({
                "model": "small", "temperature": 0.9, "max_tokens": 50,
                "messages": [{"role": "system", "content": "Help with LLMVega."}, {"role": "user", "content": "hi"}],
            })
        );
        // A response's text input becomes the user's message after the prompt's.
        let mut raw = obj(json!({"model": "big", "input": "hello"}));
        apply(Kind::Responses, &mut raw, &def(), &filled).unwrap();
        assert_eq!(raw["model"], "big");
        assert_eq!(raw["input"][1], json!({"role": "user", "content": "hello"}));
    }

    #[test]
    fn what_a_request_gets_wrong_is_said() {
        let e = fill(&def(), &Map::new()).unwrap_err();
        assert!(e.message.contains("`product`"), "{}", e.message);
        for bad in [
            json!({"prompt_variables": {}}),
            json!({"prompt_id": 3}),
            json!({"prompt_id": "a", "prompt_variables": [1]}),
            json!({"prompt_id": "a", "prompt_version": 0}),
        ] {
            assert!(asked(&mut obj(bad.clone())).is_err(), "{bad}");
        }
        assert!(asked(&mut obj(json!({"model": "a"}))).unwrap().is_none());
    }
}
