//! The `llmvega` command line's management commands, made from the management API's own OpenAPI
//! document, so that every operation has a command and none goes stale: `llmvega keys create
//! --name ci`, `llmvega teams members add TEAM --user-id U`, `llmvega usage query --from …`.
//!
//! A command is the path's words, then an action, then the path's parameters in order. The action
//! is what follows a colon in the path (`usage:query` → `usage query`), or comes from the method:
//! `list` and `get`, `create` (or `add`), `update`, `delete` (or `remove`); a `POST` to a path
//! that is not a collection is named by its last word (`alert_rules/{id}/test` → `alert-rules test
//! ID`), as is a `GET` of something that is neither a list nor a resource of its own. `get` and
//! `list` may be left out. Options fill the body's fields and the query, with values read as the
//! schema says: strings stay strings, and anything else is read as JSON, or as a comma-separated
//! list for arrays.
//!
//! `llmvega login` signs in through a browser (the gateway's `/auth/cli/*` flow) and keeps the
//! short-lived key it collects in a file only the owner can read.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::Duration,
};

use reqwest::Method;
use serde_json::{Map, Value, json};

/// One management API operation and the command for it.
#[derive(Debug, Clone)]
pub struct Operation {
    pub words: Vec<String>,
    pub action: String,
    pub params: Vec<String>,
    pub method: Method,
    pub path: String,
    pub summary: String,
    query: Vec<(String, Value)>,
    body: Option<Value>,
}

impl Operation {
    /// The command as typed, with its parameters as placeholders.
    pub fn usage(&self) -> String {
        let mut parts = self.words.clone();
        parts.push(self.action.clone());
        parts.extend(self.params.iter().map(|p| p.to_uppercase()));
        parts.join(" ")
    }

    fn answers_to(&self, word: &str) -> bool {
        word == self.action
            || matches!((self.action.as_str(), word), ("create", "add") | ("delete", "remove") | ("list", "ls"))
    }
}

/// Where requests go, and with which key.
#[derive(Debug, Clone)]
pub struct Target {
    pub url: String,
    pub key: Option<String>,
}

/// What a command answered.
#[derive(Debug)]
pub enum Answer {
    Json(Value),
    Bytes(Vec<u8>),
    Nothing,
    /// Help text, for `--help` or a command typed in part.
    Help(String),
}

fn kebab(word: &str) -> String {
    let mut out = String::new();
    for (i, c) in word.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('-');
            }
            out.push(c.to_ascii_lowercase());
        } else if c == '_' {
            out.push('-');
        } else {
            out.push(c);
        }
    }
    out
}

fn resolve<'a>(spec: &'a Value, schema: &'a Value) -> &'a Value {
    match schema.get("$ref").and_then(Value::as_str).and_then(|r| r.strip_prefix("#/components/schemas/")) {
        Some(name) => resolve(spec, &spec["components"]["schemas"][name]),
        None => schema,
    }
}

fn is_list(spec: &Value, op: &Value) -> bool {
    let schema = &op["responses"]["200"]["content"]["application/json"]["schema"];
    let schema = resolve(spec, schema);
    schema["type"] == "array" || (schema["properties"]["data"]["type"] == "array")
}

/// Every operation under `/admin/v1`, as commands.
pub fn operations(spec: &Value) -> Vec<Operation> {
    let Some(paths) = spec["paths"].as_object() else { return vec![] };
    let mut out = Vec::new();
    for (path, item) in paths {
        let Some(rest) = path.strip_prefix("/admin/v1/") else { continue };
        if rest == "openapi.json" {
            continue;
        }
        let (rest, verb) = match rest.rsplit_once(':') {
            Some((r, v)) if !v.contains('/') => (r, Some(kebab(v))),
            _ => (rest, None),
        };
        let segments: Vec<&str> = rest.split('/').collect();
        let mut words: Vec<String> = Vec::new();
        let mut params = Vec::new();
        for s in &segments {
            match s.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                Some(p) => params.push(p.to_string()),
                None => words.push(kebab(s)),
            }
        }
        let ends_in_param = segments.last().is_some_and(|s| s.starts_with('{'));
        let has = |m: &str| item.get(m).is_some();
        let has_child = paths.keys().any(|p| p.starts_with(&format!("{path}/{{")));
        for (name, op) in item.as_object().into_iter().flatten() {
            let Ok(method) = name.to_uppercase().parse::<Method>() else { continue };
            if !matches!(name.as_str(), "get" | "post" | "put" | "patch" | "delete") {
                continue;
            }
            let mut words = words.clone();
            let action = match (&verb, name.as_str()) {
                (Some(v), _) => v.clone(),
                (None, "get") if ends_in_param || !(is_list(spec, op) || has("post")) => {
                    // A single word, or a resource that is also changed here, is fetched with `get`;
                    // anything else is named by its last word.
                    if ends_in_param || words.len() == 1 || has("put") || has("patch") || has("delete") {
                        "get".into()
                    } else {
                        words.pop().unwrap_or_default()
                    }
                }
                (None, "get") => "list".into(),
                (None, "post") if ends_in_param || has("get") || has_child || words.len() == 1 => "create".into(),
                (None, "post") => words.pop().unwrap_or_default(),
                (None, "put") => {
                    if has("patch") {
                        "replace".into()
                    } else {
                        "update".into()
                    }
                }
                (None, "patch") => "update".into(),
                (None, _) => "delete".into(),
            };
            let mut query = Vec::new();
            for p in op["parameters"].as_array().into_iter().flatten() {
                if p["in"] == "query"
                    && let Some(n) = p["name"].as_str()
                {
                    query.push((n.to_string(), p["schema"].clone()));
                }
            }
            let body = op["requestBody"]["content"]["application/json"]["schema"].clone();
            let body = (!body.is_null()).then(|| resolve(spec, &body).clone());
            out.push(Operation {
                words,
                action,
                params: params.clone(),
                method,
                path: path.clone(),
                summary: op["summary"].as_str().unwrap_or_default().to_string(),
                query,
                body,
            });
        }
    }
    out.sort_by_key(|o| o.usage());
    out
}

/// Every command, one per line, for `llmvega commands`.
pub fn listing(ops: &[Operation]) -> String {
    let width = ops.iter().map(|o| o.usage().len()).max().unwrap_or(0);
    ops.iter().map(|o| format!("{:width$}  {}\n", o.usage(), o.summary)).collect()
}

fn help(spec: &Value, op: &Operation) -> String {
    let mut text = format!("{}\n\n  llmvega {}\n\n  {} {}\n", op.summary, op.usage(), op.method, op.path);
    let mut options: Vec<(String, String)> =
        op.query.iter().map(|(n, s)| (format!("--{}", kebab(n)), format!("{} (query)", type_name(spec, s)))).collect();
    if let Some(body) = &op.body {
        let required: BTreeSet<&str> =
            body["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        for (n, s) in body["properties"].as_object().into_iter().flatten() {
            let mut about = type_name(spec, s);
            if required.contains(n.as_str()) {
                about.push_str(", required");
            }
            if let Some(d) = s["description"].as_str() {
                about = format!("{about}. {}", d.lines().next().unwrap_or_default());
            }
            options.push((format!("--{}", kebab(n)), about));
        }
    }
    if op.body.is_some() {
        options.push(("--data JSON|@FILE".into(), "the whole body; options given beside it replace its fields".into()));
    }
    if op.method == Method::GET && is_paged(op) {
        options.push(("--all".into(), "follow every page and print them as one list".into()));
    }
    if !options.is_empty() {
        let width = options.iter().map(|(o, _)| o.len()).max().unwrap_or(0);
        text.push_str("\nOptions:\n");
        for (o, about) in options {
            text.push_str(&format!("  {o:width$}  {about}\n"));
        }
    }
    text.push_str(
        "\nEvery command also takes --gateway-url and --gateway-key (else LLMVEGA_URL and LLMVEGA_API_KEY,\n\
         else the key `llmvega login` kept), and --if-match and --idempotency-key, sent as those headers.\n",
    );
    text
}

fn is_paged(op: &Operation) -> bool {
    op.query.iter().any(|(n, _)| n == "cursor")
}

fn type_name(spec: &Value, schema: &Value) -> String {
    let schema = resolve(spec, schema);
    match &schema["type"] {
        Value::String(t) => t.clone(),
        Value::Array(ts) => ts.iter().filter_map(Value::as_str).filter(|t| *t != "null").collect::<Vec<_>>().join("|"),
        _ if schema.get("enum").is_some() => "string".into(),
        _ => "JSON".into(),
    }
}

/// A value typed as the schema says.
fn typed(spec: &Value, schema: Option<&Value>, text: &str) -> Value {
    let Some(schema) = schema.map(|s| resolve(spec, s)) else {
        return serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.into()));
    };
    let types: Vec<&str> = match &schema["type"] {
        Value::String(t) => vec![t.as_str()],
        Value::Array(ts) => ts.iter().filter_map(Value::as_str).filter(|t| *t != "null").collect(),
        _ => vec![],
    };
    if types == ["string"] || (types.is_empty() && schema.get("enum").is_some()) {
        return Value::String(text.into());
    }
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        return v;
    }
    if types.contains(&"array") {
        let items = schema.get("items");
        return Value::Array(text.split(',').map(|t| typed(spec, items, t.trim())).collect());
    }
    Value::String(text.into())
}

fn is_bool(spec: &Value, schema: Option<&Value>) -> bool {
    schema.is_some_and(|s| type_name(spec, s) == "boolean")
}

/// The command `args` names, and the arguments left after its words.
/// With `for_help`, the parameters need not be given.
fn find<'a>(
    ops: &'a [Operation],
    args: &[String],
    for_help: bool,
) -> Result<(&'a Operation, Vec<String>, Vec<String>), String> {
    let positional: Vec<&String> = {
        // Words before the first option; options' values are sorted out once the command is known.
        let mut v = Vec::new();
        for a in args {
            if a.starts_with('-') {
                break;
            }
            v.push(a);
        }
        v
    };
    let mut best: Option<(&Operation, usize)> = None;
    for op in ops {
        let n = op.words.len();
        if positional.len() < n || positional[..n].iter().zip(&op.words).any(|(a, w)| *a != w) {
            continue;
        }
        let rest = &positional[n..];
        let explicit = rest.first().is_some_and(|w| op.answers_to(w));
        let implicit = matches!(op.action.as_str(), "get" | "list")
            && !rest.first().is_some_and(|w| ops.iter().any(|o| o.words == op.words && o.answers_to(w)));
        let used = if explicit { n + 1 } else { n };
        if !(explicit || implicit) {
            continue;
        }
        // A command needs its parameters, which may come after options too: count them all.
        let given = count_positionals(args) - used;
        if given != op.params.len() && !(for_help && explicit) {
            continue;
        }
        if best.is_none_or(|(_, u)| used > u) {
            best = Some((op, used));
        }
    }
    let Some((op, used)) = best else {
        return Err(no_match(ops, &positional));
    };
    let (mut params, mut options) = (Vec::new(), Vec::new());
    let mut skipped = 0;
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        if a.starts_with('-') {
            options.push(a.clone());
            // A value follows unless it is a flag on its own, which is settled once the schema is known.
            if !a.contains('=')
                && let Some(next) = it.peek()
                && !next.starts_with("--")
                && takes_value(a)
            {
                options.push(it.next().cloned().unwrap_or_default());
            }
        } else if skipped < used {
            skipped += 1;
        } else {
            params.push(a.clone());
        }
    }
    Ok((op, params, options))
}

/// Options that never take a value.
fn takes_value(flag: &str) -> bool {
    !matches!(flag, "--all" | "-h" | "--help")
}

/// Positional arguments: everything that is neither an option nor an option's value. Options are
/// taken to have a value unless the next argument is another option; boolean options written alone
/// come last or before another option, or are written `--flag=true`.
fn count_positionals(args: &[String]) -> usize {
    let mut n = 0;
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        if a.starts_with('-') {
            if !a.contains('=')
                && takes_value(a)
                && let Some(next) = it.peek()
                && !next.starts_with("--")
            {
                it.next();
            }
        } else {
            n += 1;
        }
    }
    n
}

fn no_match(ops: &[Operation], words: &[&String]) -> String {
    let mut prefix: Vec<&String> = words.to_vec();
    while !prefix.is_empty() {
        let near: Vec<&Operation> = ops
            .iter()
            .filter(|o| o.words.len() >= prefix.len() && o.words.iter().zip(&prefix).all(|(w, p)| w == *p))
            .collect();
        if !near.is_empty() {
            let lines: Vec<String> = near.iter().map(|o| format!("  llmvega {}", o.usage())).collect();
            return format!("no command `{}`; did you mean one of:\n{}", join(words), lines.join("\n"));
        }
        prefix.pop();
    }
    format!("no command `{}`; `llmvega commands` lists them all", join(words))
}

fn join(words: &[&String]) -> String {
    words.iter().map(|w| w.as_str()).collect::<Vec<_>>().join(" ")
}

struct Request {
    query: Vec<(String, String)>,
    body: Option<Value>,
    headers: Vec<(&'static str, String)>,
    all: bool,
    target: Target,
}

fn read_data(text: &str) -> Result<Value, String> {
    let text = match text.strip_prefix('@') {
        Some("-") => std::io::read_to_string(std::io::stdin()).map_err(|e| format!("cannot read stdin: {e}"))?,
        Some(path) => std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?,
        None => text.to_string(),
    };
    serde_json::from_str(&text).map_err(|e| format!("--data is not JSON: {e}"))
}

fn build(spec: &Value, op: &Operation, options: &[String], mut target: Target) -> Result<Request, String> {
    let props = op.body.as_ref().and_then(|b| b["properties"].as_object());
    let free_form = op.body.as_ref().is_some_and(|b| b.get("properties").is_none());
    let mut body: Option<Value> = None;
    let mut fields = Map::new();
    let mut query = Vec::new();
    let mut headers = Vec::new();
    let mut all = false;
    let mut i = 0;
    while i < options.len() {
        let raw = &options[i];
        i += 1;
        let (flag, inline) = match raw.split_once('=') {
            Some((f, v)) => (f, Some(v.to_string())),
            None => (raw.as_str(), None),
        };
        let name = flag.trim_start_matches('-').replace('-', "_");
        let query_schema = op.query.iter().find(|(n, _)| *n == name).map(|(_, s)| s);
        let body_schema = props.and_then(|p| p.get(&name));
        let lone = inline.is_none() && options.get(i).is_none_or(|v| v.starts_with("--"));
        let mut value = || -> Result<String, String> {
            if let Some(v) = &inline {
                return Ok(v.clone());
            }
            if is_bool(spec, body_schema.or(query_schema)) && lone {
                return Ok("true".into());
            }
            let v = options.get(i).cloned().ok_or_else(|| format!("{flag} needs a value"))?;
            i += 1;
            Ok(v)
        };
        match name.as_str() {
            "gateway_url" => target.url = value()?,
            "gateway_key" => target.key = Some(value()?),
            "all" => all = true,
            "data" | "d" => body = Some(read_data(&value()?)?),
            "if_match" => headers.push(("if-match", value()?)),
            "idempotency_key" => headers.push(("idempotency-key", value()?)),
            _ if query_schema.is_some() => query.push((name, value()?)),
            _ if body_schema.is_some() || (free_form && op.body.is_some()) => {
                let v = value()?;
                fields.insert(name, typed(spec, body_schema, &v));
            }
            _ => {
                let mut known: Vec<String> = op.query.iter().map(|(n, _)| format!("--{}", kebab(n))).collect();
                known.extend(props.into_iter().flatten().map(|(n, _)| format!("--{}", kebab(n))));
                return Err(format!(
                    "`llmvega {}` has no option {flag}{}",
                    op.usage(),
                    if known.is_empty() { String::new() } else { format!("; it takes {}", known.join(", ")) }
                ));
            }
        }
    }
    let body = match (body, fields.is_empty(), &op.body) {
        (Some(Value::Object(mut b)), _, _) => {
            b.extend(fields);
            Some(Value::Object(b))
        }
        (Some(_), false, _) => return Err("options cannot add fields to a --data that is not an object".into()),
        (Some(other), true, _) => Some(other),
        (None, false, _) => Some(Value::Object(fields)),
        (None, true, Some(_)) => Some(json!({})),
        (None, true, None) => None,
    };
    Ok(Request { query, body, headers, all, target })
}

fn encode(segment: &str) -> String {
    let mut out = String::new();
    for b in segment.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Runs the management command `args` (everything after `llmvega`).
pub async fn run(spec: &Value, args: &[String], target: Target) -> Result<Answer, String> {
    let ops = operations(spec);
    let wants_help = args.iter().any(|a| a == "--help" || a == "-h");
    let args: Vec<String> = args.iter().filter(|a| *a != "--help" && *a != "-h").cloned().collect();
    let found = find(&ops, &args, wants_help);
    if wants_help {
        return Ok(Answer::Help(match found {
            Ok((op, _, _)) => help(spec, op),
            Err(e) => e,
        }));
    }
    let (op, params, options) = found?;
    let req = build(spec, op, &options, target)?;
    let mut path = op.path.clone();
    for (name, value) in op.params.iter().zip(&params) {
        path = path.replace(&format!("{{{name}}}"), &encode(value));
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(|e| format!("cannot make an HTTP client: {e}"))?;
    let url = format!("{}{path}", req.target.url.trim_end_matches('/'));
    let send = |cursor: Option<String>| {
        let mut r = client.request(op.method.clone(), &url).query(&req.query);
        if let Some(c) = cursor {
            r = r.query(&[("cursor", c)]);
        }
        if let Some(key) = &req.target.key {
            r = r.bearer_auth(key);
        }
        for (name, value) in &req.headers {
            r = r.header(*name, value);
        }
        if let Some(body) = &req.body {
            r = r.json(body);
        }
        r.send()
    };
    if req.all && is_paged(op) {
        let mut items = Vec::new();
        let mut cursor = None;
        loop {
            let page = match answer(send(cursor).await, &url).await? {
                Answer::Json(v) => v,
                _ => return Err("expected a page of results".into()),
            };
            items.extend(page["data"].as_array().cloned().unwrap_or_default());
            match page["next_cursor"].as_str() {
                Some(c) if page["has_more"] == true => cursor = Some(c.to_string()),
                _ => break,
            }
        }
        return Ok(Answer::Json(Value::Array(items)));
    }
    answer(send(None).await, &url).await
}

async fn answer(sent: reqwest::Result<reqwest::Response>, url: &str) -> Result<Answer, String> {
    let resp = sent.map_err(|e| format!("cannot reach {url}: {e}"))?;
    let status = resp.status();
    let json = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.contains("json"));
    let bytes = resp.bytes().await.map_err(|e| format!("the answer was cut off: {e}"))?;
    if !status.is_success() {
        let problem: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let detail = problem["detail"].as_str().or(problem["title"].as_str()).map(str::to_string);
        let detail = detail.unwrap_or_else(|| String::from_utf8_lossy(&bytes).trim().to_string());
        let code = problem["code"].as_str().map(|c| format!(" {c}")).unwrap_or_default();
        let hint = if status == reqwest::StatusCode::UNAUTHORIZED {
            "\n(sign in with `llmvega login`, or set LLMVEGA_API_KEY)"
        } else {
            ""
        };
        return Err(format!("{}{code}: {detail}{hint}", status.as_u16()));
    }
    if bytes.is_empty() {
        return Ok(Answer::Nothing);
    }
    if json {
        return serde_json::from_slice(&bytes).map(Answer::Json).map_err(|e| format!("the answer is not JSON: {e}"));
    }
    Ok(Answer::Bytes(bytes.to_vec()))
}

// ---------------------------------------------------------------------------------------------
// Signing in

/// What `llmvega login` keeps.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Credentials {
    pub url: String,
    pub key: String,
    #[serde(default)]
    pub key_id: Option<String>,
    pub expires_at: Option<String>,
}

/// `LLMVEGA_CREDENTIALS`, else `$XDG_CONFIG_HOME/llmvega/credentials.json`, else
/// `~/.config/llmvega/credentials.json`.
pub fn credentials_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("LLMVEGA_CREDENTIALS") {
        return Some(PathBuf::from(p));
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("llmvega").join("credentials.json"))
}

pub fn load_credentials(path: &std::path::Path) -> Option<Credentials> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Writes the file readable by its owner only, since it holds a key.
pub fn save_credentials(path: &std::path::Path, creds: &Credentials) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    }
    let text = serde_json::to_vec_pretty(creds).map_err(|e| e.to_string())?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    }
    std::io::Write::write_all(&mut file, &text).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// The gateway and key for management commands: `--gateway-url` and `--gateway-key` (handled in
/// [`run`]), then
/// `LLMVEGA_URL` and `LLMVEGA_API_KEY`, then what `llmvega login` kept, then this machine.
pub fn default_target() -> Target {
    let saved = credentials_path().and_then(|p| load_credentials(&p));
    let url = std::env::var("LLMVEGA_URL")
        .ok()
        .or_else(|| saved.as_ref().map(|c| c.url.clone()))
        .unwrap_or_else(|| "http://127.0.0.1:4000".into());
    let key = std::env::var("LLMVEGA_API_KEY").ok().or_else(|| {
        // Kept for one gateway: not sent to another.
        saved.filter(|c| c.url.trim_end_matches('/') == url.trim_end_matches('/')).map(|c| c.key)
    });
    Target { url, key }
}

/// Signs in through a browser: `show` is given the page to open and the code to compare.
pub async fn login(url: &str, show: &(dyn Fn(&str, &str) + Sync)) -> Result<Credentials, String> {
    let base = url.trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| format!("cannot make an HTTP client: {e}"))?;
    let started = match answer(client.post(format!("{base}/auth/cli/start")).send().await, base).await? {
        Answer::Json(v) => v,
        _ => return Err("the gateway did not start a sign-in".into()),
    };
    let device = started["device_code"].as_str().ok_or("the gateway did not start a sign-in")?;
    let code = started["user_code"].as_str().unwrap_or_default();
    let page = started["verification_uri"].as_str().unwrap_or_default();
    // Without a public address configured, the gateway gives only the path.
    let page = if page.starts_with('/') { format!("{base}{page}") } else { page.to_string() };
    show(&page, code);
    let mut interval = started["interval"].as_u64().unwrap_or(5);
    let deadline = std::time::Instant::now() + Duration::from_secs(started["expires_in"].as_u64().unwrap_or(600));
    loop {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        if std::time::Instant::now() > deadline {
            return Err("the sign-in expired before it was approved; run `llmvega login` again".into());
        }
        let resp = client
            .post(format!("{base}/auth/cli/token"))
            .json(&json!({"device_code": device}))
            .send()
            .await
            .map_err(|e| format!("cannot reach {base}: {e}"))?;
        let ok = resp.status().is_success();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        if ok {
            let key = body["key"].as_str().ok_or("the gateway sent no key")?;
            return Ok(Credentials {
                url: base.to_string(),
                key: key.to_string(),
                key_id: body["key_id"].as_str().map(str::to_string),
                expires_at: body["expires_at"].as_str().map(str::to_string),
            });
        }
        match body["code"].as_str() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval += 5,
            _ => {
                let detail = body["detail"].as_str().unwrap_or("the sign-in was refused");
                return Err(detail.to_string());
            }
        }
    }
}

/// Deletes the key `llmvega login` kept, on the gateway and then here. The file goes either way;
/// the answer says whether the key itself was deleted, or works until it expires.
pub async fn logout(path: &std::path::Path) -> Result<bool, String> {
    let Some(creds) = load_credentials(path) else { return Err("no key was kept".into()) };
    let mut revoked = false;
    if let Some(id) = &creds.key_id {
        let url = format!("{}/admin/v1/keys/{}", creds.url.trim_end_matches('/'), encode(id));
        let client = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().map_err(|e| e.to_string())?;
        revoked = client.delete(url).bearer_auth(&creds.key).send().await.is_ok_and(|r| r.status().is_success());
    }
    std::fs::remove_file(path).map_err(|e| format!("cannot delete {}: {e}", path.display()))?;
    Ok(revoked)
}

/// Opens `page` in the browser, if this machine has a way to. Failing is fine: it is printed too.
pub fn open_browser(page: &str) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program)
        .arg(page)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Each command's words, to check they are all different.
pub fn command_keys(ops: &[Operation]) -> BTreeMap<(Vec<String>, String, usize), Vec<String>> {
    let mut seen: BTreeMap<(Vec<String>, String, usize), Vec<String>> = BTreeMap::new();
    for op in ops {
        seen.entry((op.words.clone(), op.action.clone(), op.params.len()))
            .or_default()
            .push(format!("{} {}", op.method, op.path));
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ops() -> (Value, Vec<Operation>) {
        let spec = serde_json::to_value(crate::openapi()).unwrap();
        let ops = operations(&spec);
        (spec, ops)
    }

    fn named(ops: &[Operation], usage: &str) -> Operation {
        ops.iter().find(|o| o.usage() == usage).cloned().unwrap_or_else(|| panic!("no `{usage}` in\n{}", listing(ops)))
    }

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn every_operation_has_a_command_of_its_own() {
        let (_, ops) = ops();
        assert!(ops.len() > 150, "{}", ops.len());
        let clashes: Vec<_> = command_keys(&ops).into_iter().filter(|(_, v)| v.len() > 1).collect();
        assert!(clashes.is_empty(), "{clashes:#?}");
    }

    #[test]
    fn commands_read_as_the_documentation_says() {
        let (_, ops) = ops();
        for (usage, method, path) in [
            ("keys create", "POST", "/admin/v1/keys"),
            ("keys list", "GET", "/admin/v1/keys"),
            ("keys get ID", "GET", "/admin/v1/keys/{id}"),
            ("teams members create ID", "POST", "/admin/v1/teams/{id}/members"),
            ("teams members delete ID USER_ID", "DELETE", "/admin/v1/teams/{id}/members/{user_id}"),
            ("teams members batch-add ID", "POST", "/admin/v1/teams/{id}/members:batchAdd"),
            ("usage query", "POST", "/admin/v1/usage:query"),
            ("alert-rules test ID", "POST", "/admin/v1/alert_rules/{id}/test"),
            ("cache flushall", "POST", "/admin/v1/cache/flushall"),
            ("router settings get", "GET", "/admin/v1/router/settings"),
            ("router settings update", "PUT", "/admin/v1/router/settings"),
            ("exports download ID", "GET", "/admin/v1/exports/{id}/download"),
            ("teams available", "GET", "/admin/v1/teams/available"),
            ("status get", "GET", "/admin/v1/status"),
            ("alert-rules list", "GET", "/admin/v1/alert_rules"),
            ("stored-models test", "POST", "/admin/v1/stored_models:test"),
            ("stored-models test ID", "POST", "/admin/v1/stored_models/{id}:test"),
        ] {
            let op = named(&ops, usage);
            assert_eq!((op.method.as_str(), op.path.as_str()), (method, path), "{usage}");
        }
    }

    #[test]
    fn get_and_list_may_be_left_out_and_aliases_are_understood() {
        let (_, ops) = ops();
        let found = |text: &str| find(&ops, &args(text), false).map(|(op, params, _)| (op.usage(), params));
        assert_eq!(found("teams").unwrap().0, "teams list");
        assert_eq!(found("teams T1").unwrap(), ("teams get ID".into(), vec!["T1".into()]));
        assert_eq!(
            found("teams members add T1 --user-id U").unwrap(),
            ("teams members create ID".into(), vec!["T1".into()])
        );
        assert_eq!(found("teams members remove T1 U1").unwrap().1, ["T1", "U1"]);
        assert_eq!(found("keys list --team-id T --limit 5").unwrap().0, "keys list");
        assert_eq!(found("status").unwrap().0, "status get");
        // A forgotten parameter is not taken as a resource called `delete`.
        assert!(found("keys delete").is_err());
        let err = found("teams frobnicate now").unwrap_err();
        assert!(err.contains("llmvega teams members create ID"), "{err}");
    }

    #[test]
    fn options_are_typed_by_the_schema() {
        let (spec, ops) = ops();
        let op = named(&ops, "keys create");
        let req = build(
            &spec,
            &op,
            &args("--name 123 --models gpt,claude --metadata {\"a\":1} --expires-in-secs 60"),
            Target { url: "u".into(), key: None },
        )
        .unwrap();
        assert_eq!(
            req.body.unwrap(),
            json!({"name": "123", "models": ["gpt", "claude"], "metadata": {"a": 1}, "expires_in_secs": 60})
        );
        let err = build(&spec, &op, &args("--nmae x"), Target { url: "u".into(), key: None }).err().unwrap();
        assert!(err.contains("no option --nmae") && err.contains("--name"), "{err}");
        let list = named(&ops, "keys list");
        let req = build(&spec, &list, &args("--team-id T --limit 5"), Target { url: "u".into(), key: None }).unwrap();
        assert_eq!(req.query, [("team_id".to_string(), "T".to_string()), ("limit".into(), "5".into())]);
        assert!(req.body.is_none());
    }

    #[test]
    fn data_is_the_body_and_options_replace_its_fields() {
        let (spec, ops) = ops();
        let op = named(&ops, "keys create");
        let req = build(
            &spec,
            &op,
            &["--data".into(), r#"{"name":"a","models":["x"]}"#.into(), "--name".into(), "b".into()],
            Target { url: "u".into(), key: None },
        )
        .unwrap();
        assert_eq!(req.body.unwrap(), json!({"name": "b", "models": ["x"]}));
    }

    #[test]
    fn help_names_the_route_and_the_options() {
        let (spec, ops) = ops();
        let text = help(&spec, &named(&ops, "keys create"));
        assert!(
            text.contains("POST /admin/v1/keys") && text.contains("--expires-in") && text.contains("--data"),
            "{text}"
        );
        let text = help(&spec, &named(&ops, "keys list"));
        assert!(text.contains("--team-id") && text.contains("--all"), "{text}");
    }

    #[test]
    fn credentials_are_readable_by_their_owner_only() {
        let dir = std::env::temp_dir().join(format!("lv-cred-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join("nested").join("credentials.json");
        let creds = Credentials { url: "http://x".into(), key: "sk-abc".into(), key_id: None, expires_at: None };
        save_credentials(&path, &creds).unwrap();
        assert_eq!(load_credentials(&path).unwrap().key, "sk-abc");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
