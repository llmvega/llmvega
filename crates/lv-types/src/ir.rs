//! Provider-neutral internal representation (ARCHITECTURE.md §5.2).
//!
//! Every ingress format is decoded into a [`Conversation`]; every provider adapter encodes a
//! `Conversation` into its own request format and decodes responses into a [`ModelOutput`] or a
//! stream of [`OutputDelta`]s. The IR is a superset of the major APIs so that translating
//! between them does not silently lose information: anything without an IR equivalent is carried
//! in [`Block::Opaque`], and anything a target cannot represent is recorded in a
//! [`TransformReport`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Conversation {
    /// The model as requested by the client (a model group name, alias or `provider/model`).
    pub model: String,
    /// Leading system instructions.
    pub system: Vec<Block>,
    pub turns: Vec<Turn>,
    pub tools: Vec<ToolDef>,
    pub tool_choice: Option<ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    pub generation: GenerationParams,
    pub output: OutputSpec,
    pub reasoning: Option<ReasoningSpec>,
    pub stream: bool,
    /// Client asked for a usage chunk at the end of the stream.
    pub stream_include_usage: bool,
    pub user: Option<String>,
    pub metadata: Map<String, Value>,
    /// Explicit provider-specific options, namespaced by provider id (`anthropic`, `bedrock`, …).
    pub provider_options: BTreeMap<String, Map<String, Value>>,
    /// Top-level request parameters the ingress codec did not recognise. Adapters that speak the
    /// same dialect as the ingress format pass them through; others drop and report them.
    pub extra_params: Map<String, Value>,
}

impl Conversation {
    pub fn provider_options(&self, provider: &str) -> Option<&Map<String, Value>> {
        self.provider_options.get(provider)
    }

    /// Concatenated text of the whole conversation, used for token estimation.
    pub fn text_for_estimation(&self) -> String {
        let mut out = String::new();
        for block in self.system.iter().chain(self.turns.iter().flat_map(|t| t.blocks.iter())) {
            block.append_text(&mut out);
            out.push('\n');
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// A system message that appears after the first turn.
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub role: Role,
    pub blocks: Vec<Block>,
    /// Participant name (OpenAI `name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Turn {
    pub fn new(role: Role, blocks: Vec<Block>) -> Self {
        Self { role, blocks, name: None }
    }

    pub fn user_text(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![Block::text(text)])
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Image {
        source: MediaSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    Audio {
        source: MediaSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<String>,
    },
    Document {
        source: MediaSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(default)]
        redacted: bool,
    },
    ToolCall {
        id: String,
        name: String,
        /// JSON-encoded arguments, kept as text because models can emit invalid JSON.
        arguments: String,
    },
    ToolResult {
        tool_call_id: String,
        content: Vec<Block>,
        #[serde(default)]
        is_error: bool,
    },
    Refusal {
        text: String,
    },
    /// Provider-native content with no IR equivalent. Passed through only to the same provider.
    Opaque {
        provider: String,
        raw: Value,
    },
}

impl Block {
    pub fn text(text: impl Into<String>) -> Self {
        Block::Text { text: text.into(), cache_control: None }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Block::Text { text, .. } => Some(text),
            _ => None,
        }
    }

    fn append_text(&self, out: &mut String) {
        match self {
            Block::Text { text, .. } | Block::Thinking { text, .. } | Block::Refusal { text } => out.push_str(text),
            Block::ToolCall { name, arguments, .. } => {
                out.push_str(name);
                out.push_str(arguments);
            }
            Block::ToolResult { content, .. } => {
                for b in content {
                    b.append_text(out);
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaSource {
    Url { url: String },
    Base64 { media_type: String, data: String },
    FileId { file_id: String },
}

impl MediaSource {
    /// Parses `data:<media_type>;base64,<data>` URLs into [`MediaSource::Base64`].
    pub fn from_url(url: &str) -> Self {
        if let Some(rest) = url.strip_prefix("data:")
            && let Some((meta, data)) = rest.split_once(',')
            && let Some(media_type) = meta.strip_suffix(";base64")
        {
            return MediaSource::Base64 { media_type: media_type.to_string(), data: data.to_string() };
        }
        MediaSource::Url { url: url.to_string() }
    }

    pub fn to_url(&self) -> Option<String> {
        match self {
            MediaSource::Url { url } => Some(url.clone()),
            MediaSource::Base64 { media_type, data } => Some(format!("data:{media_type};base64,{data}")),
            MediaSource::FileId { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema of the arguments.
    pub parameters: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "name", rename_all = "snake_case")]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Tool(String),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GenerationParams {
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<u32>,
    pub stop: Vec<String>,
    pub presence_penalty: Option<f64>,
    pub frequency_penalty: Option<f64>,
    pub seed: Option<i64>,
    pub n: Option<u32>,
    pub logit_bias: Option<Map<String, Value>>,
    pub logprobs: Option<bool>,
    pub top_logprobs: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputSpec {
    #[default]
    Text,
    JsonObject,
    JsonSchema {
        name: String,
        schema: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReasoningSpec {
    /// `minimal` | `low` | `medium` | `high` | provider-specific values.
    pub effort: Option<String>,
    /// Explicit thinking budget (Anthropic `budget_tokens`, Gemini `thinkingBudget`).
    pub budget_tokens: Option<u32>,
}

// ---------------------------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelOutput {
    pub id: String,
    /// Model name as reported by the provider.
    pub model: String,
    pub created: i64,
    pub choices: Vec<Choice>,
    pub usage: Option<Usage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_fingerprint: Option<String>,
    /// Provider-specific response fields with no IR equivalent.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub provider_fields: Map<String, Value>,
}

impl ModelOutput {
    pub fn text(&self) -> String {
        let mut out = String::new();
        if let Some(choice) = self.choices.first() {
            for b in &choice.blocks {
                if let Some(t) = b.as_text() {
                    out.push_str(t);
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    pub index: u32,
    pub blocks: Vec<Block>,
    pub finish_reason: Option<FinishReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
    Other(String),
}

impl FinishReason {
    pub fn as_openai(&self) -> &str {
        match self {
            FinishReason::Stop => "stop",
            FinishReason::Length => "length",
            FinishReason::ToolCalls => "tool_calls",
            FinishReason::ContentFilter => "content_filter",
            FinishReason::Other(s) => s,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// All input tokens, including cached ones.
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Those of `cache_write_tokens` kept for an hour rather than five minutes, which costs more.
    #[serde(default)]
    pub cache_write_1h_tokens: u64,
    /// Reasoning tokens, included in `completion_tokens`.
    pub reasoning_tokens: u64,
    /// True when the provider did not report usage and it was estimated locally.
    pub estimated: bool,
    /// Audio among `prompt_tokens`, cached or not, and among `cache_read_tokens`; audio and images
    /// are priced apart from text.
    #[serde(default)]
    pub audio_input_tokens: u64,
    #[serde(default)]
    pub cache_read_audio_tokens: u64,
    /// Images among `prompt_tokens`, less any among `cache_read_tokens`.
    #[serde(default)]
    pub image_input_tokens: u64,
    /// Audio among `completion_tokens`.
    #[serde(default)]
    pub audio_output_tokens: u64,
}

impl Usage {
    pub fn new(prompt_tokens: u64, completion_tokens: u64) -> Self {
        Self { prompt_tokens, completion_tokens, total_tokens: prompt_tokens + completion_tokens, ..Default::default() }
    }
}

/// One incremental event of a streamed response, provider-neutral.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputDelta {
    Start { id: String, model: String, created: i64 },
    Text { choice: u32, text: String },
    Thinking { choice: u32, text: String },
    ThinkingSignature { choice: u32, signature: String },
    Refusal { choice: u32, text: String },
    ToolCallStart { choice: u32, index: u32, id: String, name: String },
    ToolCallArguments { choice: u32, index: u32, fragment: String },
    Finish { choice: u32, reason: FinishReason },
    Usage { usage: Usage },
}

/// Records what a translation could not represent faithfully.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransformReport {
    /// Fields or content dropped because the target cannot represent them.
    pub dropped: Vec<String>,
    /// Features emulated with a different mechanism (e.g. `json_schema` via a forced tool call).
    pub emulated: Vec<String>,
}

impl TransformReport {
    pub fn drop(&mut self, what: impl Into<String>) {
        let what = what.into();
        if !self.dropped.contains(&what) {
            self.dropped.push(what);
        }
    }

    pub fn emulate(&mut self, what: impl Into<String>) {
        let what = what.into();
        if !self.emulated.contains(&what) {
            self.emulated.push(what);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.dropped.is_empty() && self.emulated.is_empty()
    }

    /// Compact header form: `dropped=a,b;emulated=c`.
    pub fn header_value(&self) -> String {
        let mut parts = Vec::new();
        if !self.dropped.is_empty() {
            parts.push(format!("dropped={}", self.dropped.join(",")));
        }
        if !self.emulated.is_empty() {
            parts.push(format!("emulated={}", self.emulated.join(",")));
        }
        parts.join(";")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_urls_round_trip() {
        let src = MediaSource::from_url("data:image/png;base64,AAAA");
        assert_eq!(src, MediaSource::Base64 { media_type: "image/png".into(), data: "AAAA".into() });
        assert_eq!(src.to_url().unwrap(), "data:image/png;base64,AAAA");
        assert_eq!(MediaSource::from_url("https://x/y.png"), MediaSource::Url { url: "https://x/y.png".into() });
    }

    #[test]
    fn report_deduplicates_and_formats() {
        let mut r = TransformReport::default();
        r.drop("top_k");
        r.drop("top_k");
        r.emulate("json_schema");
        assert_eq!(r.header_value(), "dropped=top_k;emulated=json_schema");
    }
}
