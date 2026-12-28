//! Soniox transcription (the asynchronous API): the audio is uploaded (`/v1/files`), a
//! transcription started (`/v1/transcriptions`) and polled until it completes, its transcript read
//! (`/transcript`), and then the transcription and the file are deleted so neither stays with
//! Soniox.
//!
//! The deployment's model is a Soniox async model (`stt-async-v3`). The key goes as a bearer token
//! (`SONIOX_API_KEY`). Words are joined from Soniox's tokens, a token starting with a space
//! starting a word.

use std::time::Duration;

use lv_types::{Conversation, LvError, ModelOutput, TransformReport};
use serde_json::{Value, json};

use crate::{
    HttpRequest, ProviderAdapter, StreamParser, Target,
    exec::{FormValue, ForwardBody},
    media::{self, MediaBody, MediaFlow, MediaKind, MediaStep, Next, Timed, Transcript, TranscriptionAsk, poll, send},
};

const ID: &str = "soniox";
const BASE: &str = "https://api.soniox.com";

#[derive(Debug, Default)]
pub struct SonioxAdapter;

fn headers(target: &Target) -> Result<Vec<(String, String)>, LvError> {
    let key = media::api_key(target, ID, "SONIOX_API_KEY")?;
    Ok(media::with_extra(vec![("authorization".into(), format!("Bearer {key}"))], target))
}

fn id_of(reply: &media::Reply) -> Result<String, LvError> {
    reply.json(ID)?.get("id").and_then(Value::as_str).map(String::from).ok_or_else(|| media::unreadable(ID))
}

/// Soniox's tokens as words.
fn words(tokens: Option<&Value>) -> Vec<Timed> {
    let mut out: Vec<Timed> = Vec::new();
    for t in tokens.and_then(Value::as_array).into_iter().flatten() {
        let (Some(text), Some(start), Some(end)) = (
            t.get("text").and_then(Value::as_str),
            t.get("start_ms").and_then(Value::as_f64),
            t.get("end_ms").and_then(Value::as_f64),
        ) else {
            continue;
        };
        match out.last_mut() {
            Some(w) if !text.starts_with(' ') => {
                w.text.push_str(text);
                w.end = end / 1000.0;
            }
            _ => out.push(Timed { text: text.trim_start().to_string(), start: start / 1000.0, end: end / 1000.0 }),
        }
    }
    out.retain(|w| !w.text.is_empty());
    out
}

struct Job {
    base: String,
    h: Vec<(String, String)>,
    file: String,
    ask: TranscriptionAsk,
}

fn transcribe(body: &ForwardBody, target: &Target) -> Result<MediaFlow, LvError> {
    let ask = media::transcription_ask(body, ID)?;
    let base = media::base(target, BASE);
    let h = headers(target)?;
    let upload = MediaStep::post(
        format!("{base}/v1/files"),
        h.clone(),
        MediaBody::Multipart(vec![(
            "file".into(),
            FormValue::File {
                filename: ask.filename.clone(),
                content_type: Some(ask.content_type.clone()),
                data: ask.audio.clone(),
            },
        )]),
    );
    let model = target.model.clone();
    Ok(MediaFlow::new(upload, move |reply| {
        let file = id_of(&reply)?;
        let mut req = json!({"model": model, "file_id": file});
        if let Some(l) = &ask.language {
            req["language_hints"] = json!([l]);
        }
        let start = MediaStep::post(format!("{base}/v1/transcriptions"), h.clone(), MediaBody::Json(req));
        Ok(send(start, move |reply| {
            let id = id_of(&reply)?;
            Ok(wait(id, Job { base, h, file, ask }))
        }))
    }))
}

fn wait(id: String, job: Job) -> Next {
    let url = format!("{}/v1/transcriptions/{id}", job.base);
    poll(MediaStep::get(url.clone(), job.h.clone()), move |reply| {
        let v = reply.json(ID)?;
        match v.get("status").and_then(Value::as_str) {
            Some("completed") => {}
            Some("error") => {
                let message = v.get("error_message").and_then(Value::as_str).unwrap_or("the transcription failed");
                return Err(media::job_failed(ID, message));
            }
            _ => return Ok(wait(id, job)),
        }
        let duration = v.get("audio_duration_ms").and_then(Value::as_f64).map(|ms| ms / 1000.0);
        Ok(send(MediaStep::get(format!("{url}/transcript"), job.h.clone()), move |reply| {
            let v = reply.json(ID)?;
            let t = Transcript {
                text: v.get("text").and_then(Value::as_str).unwrap_or_default().to_string(),
                language: job.ask.language.clone(),
                duration,
                words: words(v.get("tokens")),
                segments: Vec::new(),
            };
            let answer = media::transcript_answer(&t, &job.ask);
            let Job { base, h, file, .. } = job;
            Ok(send(MediaStep::delete(url, h.clone()), move |_| {
                Ok(send(MediaStep::delete(format!("{base}/v1/files/{file}"), h), move |_| Ok(Next::Done(answer))))
            }))
        }))
    })
}

impl ProviderAdapter for SonioxAdapter {
    fn id(&self) -> &str {
        ID
    }

    fn build_chat(&self, _: &Conversation, _: &Target, _: &mut TransformReport) -> Result<HttpRequest, LvError> {
        Err(media::no_chat(ID))
    }

    fn parse_chat(&self, _: &Value, _: &Target) -> Result<ModelOutput, LvError> {
        Err(media::no_chat(ID))
    }

    fn stream_parser(&self, _: &Target) -> Box<dyn StreamParser> {
        Box::new(media::NoStream)
    }

    fn classify_error(&self, status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
        media::classify(ID, status, retry_after, body)
    }

    fn media(&self, path: &str, body: &ForwardBody, target: &Target) -> Option<Result<MediaFlow, LvError>> {
        Some(match MediaKind::of(path) {
            Some(MediaKind::Transcription) => transcribe(body, target),
            _ => Err(media::not_served(ID, path, "`/v1/audio/transcriptions`")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_become_words() {
        let w = words(Some(&json!([
            {"text": "Hel", "start_ms": 0, "end_ms": 100},
            {"text": "lo", "start_ms": 100, "end_ms": 300},
            {"text": " there.", "start_ms": 400, "end_ms": 900}
        ])));
        assert_eq!(w.len(), 2);
        assert_eq!((w[0].text.as_str(), w[0].end), ("Hello", 0.3));
        assert_eq!((w[1].text.as_str(), w[1].start), ("there.", 0.4));
    }
}
