//! The error reference, written as Markdown from [`ErrorKind`] and the encoders of each API's
//! error body, so that it says what the gateway returns. `guide/reference/errors.md` is this
//! function's output; a test fails when the two differ.

use crate::error::{ErrorKind, Fallbacks, LvError};
use crate::wire::{anthropic_messages, gemini_generate};

/// The error reference as Markdown.
pub fn errors_markdown() -> String {
    let example = LvError::new(ErrorKind::RateLimit, "rate limit reached for key `my-app`: 60 requests a minute")
        .with_provider("llmvega");
    let pretty = |v: serde_json::Value| serde_json::to_string_pretty(&v).unwrap_or_default();
    let mut out = String::from(
        "# Error reference\n\n\
         <!-- Written by `LV_UPDATE_REFERENCE=1 cargo test -p lv-types --test error_reference` from the code; do not edit. -->\n\n\
         Every error LLMVega returns has a stable `code`, whichever API the request came in on. The\n\
         body takes the shape of that API, so each SDK raises its usual exception, and the HTTP status\n\
         is the same for all three. Every response carries `x-llmvega-call-id`, which finds the request\n\
         in the request log (`llmvega requests get <call id>`). Rate limits, and groups whose deployments are\n\
         all cooling down, also send `Retry-After` in seconds.\n\n\
         ## Error bodies\n\n\
         The OpenAI-compatible endpoints (`/v1/chat/completions`, `/v1/responses`, `/v1/embeddings` and the\n\
         rest):\n\n",
    );
    out.push_str(&format!("```json\n{}\n```\n\n", pretty(example.to_openai_body())));
    out.push_str(
        "The Anthropic Messages API (`/v1/messages`), which has no `code`; the status and `type` tell them apart.\n\
         A stream that fails after it has started sends the same body as an `error` event, preceded by a\n\
         `: error-code <code>` comment line, which SDKs ignore:\n\n",
    );
    out.push_str(&format!("```json\n{}\n```\n\n", pretty(anthropic_messages::encode_error(&example))));
    out.push_str(
        "The Gemini API (`/v1beta/models/…`), whose `code` is the HTTP status; the stable code is the\n\
         `reason` of the `ErrorInfo` entry in `details` (upper case, domain `llmvega`):\n\n",
    );
    out.push_str(&format!("```json\n{}\n```\n\n", pretty(gemini_generate::encode_error(&example))));
    out.push_str(
        "The management API (`/admin/v1`) answers errors as problem details instead\n\
         (`application/problem+json`, with `type`, `title`, `status`, `code` and `detail`), and its codes\n\
         are its own: `invalid_request`, `not_found`, `permission_denied`, `conflict`,\n\
         `precondition_failed` and the like. The codes below are those of the model APIs.\n\n",
    );
    out.push_str(
        "## Codes\n\n\
         *Retried* and *Fallbacks* say what the router does when a deployment fails with the error:\n\
         whether it tries again (the same deployment after a backoff, or another deployment of the\n\
         group), and which `routing` fallback list it then turns to. An error the gateway raises before\n\
         routing, such as an unknown key, is returned at once.\n\n\
         | Code | HTTP | OpenAI `type` | Anthropic `type` | Gemini `status` | Retried | Fallbacks |\n\
         |---|---|---|---|---|---|---|\n",
    );
    let mut seen = Vec::new();
    for kind in ErrorKind::ALL {
        let e = LvError::new(kind, "");
        let anthropic = anthropic_messages::encode_error(&e);
        let gemini = gemini_generate::encode_error(&e);
        let retried = if kind.is_retryable() {
            "yes"
        } else if kind.is_deployment_fault() {
            "on another deployment"
        } else {
            "no"
        };
        let fallbacks = match kind.fallbacks() {
            Fallbacks::None if kind == ErrorKind::BudgetExceeded => "none, unless deployments are out of budget",
            Fallbacks::None => "none",
            Fallbacks::Generic => "`fallbacks`",
            Fallbacks::ContextWindow => "`context_window_fallbacks`",
            Fallbacks::ContentPolicy => "`content_policy_fallbacks`",
        };
        out.push_str(&format!(
            "| [`{code}`](#{code}) | {status} | `{openai}` | `{anthropic}` | `{gemini}` | {retried} | {fallbacks} |\n",
            code = kind.code(),
            status = kind.http_status(),
            openai = kind.openai_type(),
            anthropic = anthropic["error"]["type"].as_str().unwrap_or_default(),
            gemini = gemini["error"]["status"].as_str().unwrap_or_default(),
        ));
        seen.push(kind);
    }
    out.push('\n');
    // One section per code; the two budget kinds share theirs.
    let mut described: Vec<&str> = Vec::new();
    for kind in seen {
        let code = kind.code();
        if described.contains(&code) {
            out.push_str(&format!("With HTTP {}: {}\n\n", kind.http_status(), kind.explanation()));
            continue;
        }
        described.push(code);
        out.push_str(&format!("### `{code}`\n\n{}\n\n", kind.explanation()));
    }
    out.push_str(
        "## Errors from providers\n\n\
         A provider's error is classified by its status and message: 400 or 413 with a message about the\n\
         context length becomes `context_window_exceeded`, 400 with one about content policy becomes\n\
         `content_policy_violation`, 408 and 504 become `timeout`, 502, 503 and 529 become\n\
         `service_unavailable`, and the rest map to the code for their status. The provider's message is\n\
         passed on in `message`, and `provider` names the provider.\n",
    );
    out
}
