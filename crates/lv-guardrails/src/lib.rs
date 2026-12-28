//! Guardrails: services that look at what is asked and what is answered, and allow it, block it or
//! mask parts of it. Any service can be one by speaking the webhook contract
//! ([`CheckRequest`] in, [`Verdict`] out). See ARCHITECTURE.md §10.
//!
//! Speed comes first. Each call has a time limit, after which the guardrail's own `on_error` decides;
//! a guardrail that keeps failing is skipped for a while ([`Breaker`]) rather than waited on; a
//! recent answer for the same text is reused ([`VerdictCache`]); connections are kept and reused.

pub mod builtin;
mod extract;
mod webhook;

use serde::{Deserialize, Serialize};

pub use extract::{
    Format, TextRef, request_texts, request_tools, response_texts, response_tools, set_texts, stream_text,
};
pub use webhook::{Breaker, CheckFailure, VerdictCache, WebhookGuardrail, WebhookSettings, signature};

/// The schema every check request is sent with.
pub const SCHEMA: &str = "llmvega.guardrail.v1";

/// When a guardrail looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Before the model is called: can block, or mask what is sent.
    PreCall,
    /// While the model is called: can block, which cancels the call. Adds no time when it is
    /// quicker than the model.
    DuringCall,
    /// On the answer before it is returned: can block, or mask a whole answer. Streams are looked
    /// at a window at a time.
    PostCall,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::PreCall => "pre_call",
            Phase::DuringCall => "during_call",
            Phase::PostCall => "post_call",
        }
    }
}

/// One piece of text a guardrail is shown, with who wrote it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Text {
    /// `system`, `user`, `assistant`, `tool`, or `input` where there are no roles.
    pub role: String,
    pub text: String,
}

/// Who asked, as far as a guardrail needs to know.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CheckContext {
    pub request_id: String,
    pub call_type: String,
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organization_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_user: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// What a guardrail is sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckRequest {
    pub schema: String,
    pub phase: Phase,
    /// True for one window of a streamed answer; `texts` then holds the answer so far.
    #[serde(default)]
    pub streaming: bool,
    pub texts: Vec<Text>,
    /// Tools a request declares, or an answer calls, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    pub context: CheckContext,
}

/// What a guardrail answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Verdict {
    Allow,
    Block {
        #[serde(default)]
        reason: Option<String>,
    },
    /// Replacements for the texts sent, in the same order; `null` leaves one as it was.
    Mask {
        texts: Vec<Option<String>>,
    },
}

/// How one guardrail's look went, for the request log, headers and metrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    pub guardrail: String,
    pub phase: Phase,
    /// `allowed`, `blocked`, `masked`, `skipped` (its breaker was open) or `failed`.
    pub result: String,
    /// What `on_error` made of a failure: whether the request went on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub let_through: Option<bool>,
    pub ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}
