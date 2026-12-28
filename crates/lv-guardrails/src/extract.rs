//! Where the text is in each API style's requests and answers, so that a guardrail sees the same
//! thing whichever API a client uses, and a masked text goes back where it came from. Text is found
//! by JSON pointer; images, audio and files are not text and are not sent.

use serde_json::Value;

/// The API style of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// OpenAI chat completions.
    Chat,
    /// OpenAI text completions.
    Completion,
    Embedding,
    Rerank,
    /// Anthropic Messages.
    Messages,
    /// OpenAI Responses.
    Responses,
    /// Gemini generateContent.
    Gemini,
    Moderation,
    Image,
    Speech,
    /// Nothing to look at.
    Other,
}

/// One text in a document: where it is, who wrote it, and what it says.
#[derive(Debug, Clone, PartialEq)]
pub struct TextRef {
    pub pointer: String,
    pub role: String,
    pub text: String,
}

fn push(out: &mut Vec<TextRef>, doc: &Value, pointer: String, role: &str) {
    if let Some(text) = doc.pointer(&pointer).and_then(Value::as_str)
        && !text.is_empty()
    {
        out.push(TextRef { pointer, role: role.to_string(), text: text.to_string() });
    }
}

/// A string, or each text part of an array of parts (`{"type": "text"|"input_text"|..., "text"}`).
fn content(out: &mut Vec<TextRef>, doc: &Value, at: &str, role: &str) {
    match doc.pointer(at) {
        Some(Value::String(_)) => push(out, doc, at.to_string(), role),
        Some(Value::Array(parts)) => {
            for (j, part) in parts.iter().enumerate() {
                if part.get("text").is_some_and(Value::is_string) {
                    push(out, doc, format!("{at}/{j}/text"), role);
                }
            }
        }
        _ => {}
    }
}

/// A string or an array of strings, each an input of its own.
fn inputs(out: &mut Vec<TextRef>, doc: &Value, at: &str) {
    match doc.pointer(at) {
        Some(Value::String(_)) => push(out, doc, at.to_string(), "input"),
        Some(Value::Array(items)) => {
            for (i, item) in items.iter().enumerate() {
                if item.is_string() {
                    push(out, doc, format!("{at}/{i}"), "input");
                }
            }
        }
        _ => {}
    }
}

fn role_of(item: &Value, default: &str) -> String {
    item.get("role").and_then(Value::as_str).unwrap_or(default).to_string()
}

/// The text of a request.
pub fn request_texts(format: Format, doc: &Value) -> Vec<TextRef> {
    let mut out = Vec::new();
    match format {
        Format::Chat => {
            for (i, message) in doc.get("messages").and_then(Value::as_array).into_iter().flatten().enumerate() {
                content(&mut out, doc, &format!("/messages/{i}/content"), &role_of(message, "user"));
            }
        }
        Format::Messages => {
            content(&mut out, doc, "/system", "system");
            for (i, message) in doc.get("messages").and_then(Value::as_array).into_iter().flatten().enumerate() {
                content(&mut out, doc, &format!("/messages/{i}/content"), &role_of(message, "user"));
            }
        }
        Format::Responses => {
            push(&mut out, doc, "/instructions".into(), "system");
            match doc.get("input") {
                Some(Value::String(_)) => push(&mut out, doc, "/input".into(), "user"),
                Some(Value::Array(items)) => {
                    for (i, item) in items.iter().enumerate() {
                        content(&mut out, doc, &format!("/input/{i}/content"), &role_of(item, "user"));
                    }
                }
                _ => {}
            }
        }
        Format::Gemini => {
            content(&mut out, doc, "/systemInstruction/parts", "system");
            for (i, item) in doc.get("contents").and_then(Value::as_array).into_iter().flatten().enumerate() {
                let role = match item.get("role").and_then(Value::as_str) {
                    Some("model") => "assistant",
                    _ => "user",
                };
                content(&mut out, doc, &format!("/contents/{i}/parts"), role);
            }
        }
        Format::Completion => inputs(&mut out, doc, "/prompt"),
        Format::Embedding | Format::Moderation | Format::Speech => inputs(&mut out, doc, "/input"),
        Format::Rerank => {
            push(&mut out, doc, "/query".into(), "user");
            inputs(&mut out, doc, "/documents");
        }
        Format::Image => push(&mut out, doc, "/prompt".into(), "user"),
        Format::Other => {}
    }
    out
}

/// The text of a whole answer. Answers that are not text (embeddings, images, audio) have none.
pub fn response_texts(format: Format, doc: &Value) -> Vec<TextRef> {
    let mut out = Vec::new();
    let each = |key: &str| doc.get(key).and_then(Value::as_array).into_iter().flatten().enumerate();
    match format {
        Format::Chat => {
            for (i, _) in each("choices") {
                content(&mut out, doc, &format!("/choices/{i}/message/content"), "assistant");
            }
        }
        Format::Completion => {
            for (i, _) in each("choices") {
                push(&mut out, doc, format!("/choices/{i}/text"), "assistant");
            }
        }
        Format::Messages => content(&mut out, doc, "/content", "assistant"),
        Format::Responses => {
            for (i, _) in each("output") {
                content(&mut out, doc, &format!("/output/{i}/content"), "assistant");
            }
        }
        Format::Gemini => {
            for (i, _) in each("candidates") {
                content(&mut out, doc, &format!("/candidates/{i}/content/parts"), "assistant");
            }
        }
        _ => {}
    }
    out
}

/// The text one stream event adds to the answer.
pub fn stream_text(format: Format, event: &Value) -> Option<&str> {
    let text = match format {
        Format::Chat => event.pointer("/choices/0/delta/content"),
        Format::Completion => event.pointer("/choices/0/text"),
        Format::Messages => event.pointer("/delta/text"),
        Format::Responses => (event.get("type").and_then(Value::as_str) == Some("response.output_text.delta"))
            .then(|| event.get("delta"))?,
        Format::Gemini => event.pointer("/candidates/0/content/parts/0/text"),
        _ => None,
    };
    text.and_then(Value::as_str).filter(|t| !t.is_empty())
}

fn names(doc: &Value, list: &str, name_at: &str, out: &mut Vec<String>) {
    for item in doc.pointer(list).and_then(Value::as_array).into_iter().flatten() {
        if let Some(name) = item.pointer(name_at).and_then(Value::as_str) {
            out.push(name.to_string());
        }
    }
}

/// The tools a request declares, by name.
pub fn request_tools(format: Format, doc: &Value) -> Vec<String> {
    let mut out = Vec::new();
    match format {
        Format::Chat => names(doc, "/tools", "/function/name", &mut out),
        Format::Messages | Format::Responses => names(doc, "/tools", "/name", &mut out),
        Format::Gemini => {
            for (i, _) in doc.get("tools").and_then(Value::as_array).into_iter().flatten().enumerate() {
                names(doc, &format!("/tools/{i}/functionDeclarations"), "/name", &mut out);
            }
        }
        _ => {}
    }
    out
}

/// The tools a whole answer calls, by name.
pub fn response_tools(format: Format, doc: &Value) -> Vec<String> {
    let mut out = Vec::new();
    match format {
        Format::Chat => {
            for (i, _) in doc.get("choices").and_then(Value::as_array).into_iter().flatten().enumerate() {
                names(doc, &format!("/choices/{i}/message/tool_calls"), "/function/name", &mut out);
            }
        }
        Format::Messages => {
            for block in doc.get("content").and_then(Value::as_array).into_iter().flatten() {
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    out.extend(block.get("name").and_then(Value::as_str).map(String::from));
                }
            }
        }
        Format::Responses => {
            for item in doc.get("output").and_then(Value::as_array).into_iter().flatten() {
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    out.extend(item.get("name").and_then(Value::as_str).map(String::from));
                }
            }
        }
        Format::Gemini => {
            for (i, _) in doc.get("candidates").and_then(Value::as_array).into_iter().flatten().enumerate() {
                names(doc, &format!("/candidates/{i}/content/parts"), "/functionCall/name", &mut out);
            }
        }
        _ => {}
    }
    out
}

/// Puts replacements back where `refs` were found; `None` leaves one as it was.
pub fn set_texts(doc: &mut Value, refs: &[TextRef], replacements: &[Option<String>]) {
    for (r, replacement) in refs.iter().zip(replacements) {
        if let (Some(new), Some(slot)) = (replacement, doc.pointer_mut(&r.pointer)) {
            *slot = Value::String(new.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn texts(found: &[TextRef]) -> Vec<(&str, &str)> {
        found.iter().map(|t| (t.role.as_str(), t.text.as_str())).collect()
    }

    #[test]
    fn each_api_style_shows_the_same_conversation() {
        let chat = json!({"messages": [
            {"role": "system", "content": "Be brief"},
            {"role": "user", "content": [{"type": "text", "text": "Hi"}, {"type": "image_url", "image_url": {"url": "x"}}]}
        ]});
        assert_eq!(texts(&request_texts(Format::Chat, &chat)), vec![("system", "Be brief"), ("user", "Hi")]);
        let messages =
            json!({"system": "Be brief", "messages": [{"role": "user", "content": [{"type": "text", "text": "Hi"}]}]});
        assert_eq!(texts(&request_texts(Format::Messages, &messages)), vec![("system", "Be brief"), ("user", "Hi")]);
        let responses = json!({"instructions": "Be brief", "input": [{"role": "user", "content": [{"type": "input_text", "text": "Hi"}]}]});
        assert_eq!(texts(&request_texts(Format::Responses, &responses)), vec![("system", "Be brief"), ("user", "Hi")]);
        let gemini = json!({"systemInstruction": {"parts": [{"text": "Be brief"}]}, "contents": [{"role": "user", "parts": [{"text": "Hi"}]}]});
        assert_eq!(texts(&request_texts(Format::Gemini, &gemini)), vec![("system", "Be brief"), ("user", "Hi")]);
        assert_eq!(
            texts(&request_texts(Format::Embedding, &json!({"input": ["a", "b"]}))),
            vec![("input", "a"), ("input", "b")]
        );
        assert_eq!(
            texts(&request_texts(Format::Rerank, &json!({"query": "q", "documents": ["d"]}))),
            vec![("user", "q"), ("input", "d")]
        );
    }

    #[test]
    fn masked_text_goes_back_where_it_was_found() {
        let mut doc = json!({"messages": [{"role": "user", "content": [{"type": "text", "text": "card 4111 1111 1111 1111"}]}, {"role": "user", "content": "fine"}]});
        let found = request_texts(Format::Chat, &doc);
        set_texts(&mut doc, &found, &[Some("card [CARD]".into()), None]);
        assert_eq!(doc["messages"][0]["content"][0]["text"], "card [CARD]");
        assert_eq!(doc["messages"][1]["content"], "fine");
    }

    #[test]
    fn answers_and_stream_events_have_their_text_found() {
        let chat = json!({"choices": [{"message": {"role": "assistant", "content": "Hello"}}]});
        assert_eq!(texts(&response_texts(Format::Chat, &chat)), vec![("assistant", "Hello")]);
        let messages = json!({"content": [{"type": "text", "text": "Hello"}, {"type": "tool_use", "id": "t"}]});
        assert_eq!(texts(&response_texts(Format::Messages, &messages)), vec![("assistant", "Hello")]);
        let responses = json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "Hello"}]}]});
        assert_eq!(texts(&response_texts(Format::Responses, &responses)), vec![("assistant", "Hello")]);
        let gemini = json!({"candidates": [{"content": {"parts": [{"text": "Hello"}]}}]});
        assert_eq!(texts(&response_texts(Format::Gemini, &gemini)), vec![("assistant", "Hello")]);
        assert!(response_texts(Format::Embedding, &json!({"data": []})).is_empty());
        assert_eq!(
            request_tools(Format::Chat, &json!({"tools": [{"type": "function", "function": {"name": "shell"}}]})),
            vec!["shell"]
        );
        assert_eq!(request_tools(Format::Messages, &json!({"tools": [{"name": "shell"}]})), vec!["shell"]);
        assert_eq!(
            request_tools(
                Format::Gemini,
                &json!({"tools": [{"functionDeclarations": [{"name": "a"}, {"name": "b"}]}]})
            ),
            vec!["a", "b"]
        );
        let called =
            json!({"choices": [{"message": {"tool_calls": [{"function": {"name": "shell", "arguments": "{}"}}]}}]});
        assert_eq!(response_tools(Format::Chat, &called), vec!["shell"]);
        assert_eq!(
            response_tools(Format::Messages, &json!({"content": [{"type": "tool_use", "name": "shell"}]})),
            vec!["shell"]
        );

        assert_eq!(stream_text(Format::Chat, &json!({"choices": [{"delta": {"content": "He"}}]})), Some("He"));
        assert_eq!(
            stream_text(Format::Messages, &json!({"type": "content_block_delta", "delta": {"text": "He"}})),
            Some("He")
        );
        assert_eq!(
            stream_text(Format::Responses, &json!({"type": "response.output_text.delta", "delta": "He"})),
            Some("He")
        );
        assert_eq!(stream_text(Format::Responses, &json!({"type": "response.created", "delta": "x"})), None);
        assert_eq!(
            stream_text(Format::Gemini, &json!({"candidates": [{"content": {"parts": [{"text": "He"}]}}]})),
            Some("He")
        );
    }
}
