//! AssemblyAI transcription: the audio is uploaded (`/v2/upload`), a transcript job started
//! (`/v2/transcript`) and polled until it completes. Segments come from its sentences
//! (`/sentences`), and SRT and VTT from its own subtitles (`/srt`, `/vtt`).
//!
//! The deployment's model is the speech model (`universal`, `slam-1`, `best`, `nano`). The key goes
//! as `Authorization: <key>` (`ASSEMBLYAI_API_KEY`).

use std::time::Duration;

use lv_types::{Conversation, LvError, ModelOutput, TransformReport};
use serde_json::{Value, json};

use crate::{
    HttpRequest, ProviderAdapter, StreamParser, Target,
    exec::ForwardBody,
    media::{self, Answer, MediaBody, MediaFlow, MediaKind, MediaStep, Next, Transcript, TranscriptionAsk, poll, send},
};

const ID: &str = "assemblyai";
const BASE: &str = "https://api.assemblyai.com";

#[derive(Debug, Default)]
pub struct AssemblyAiAdapter;

fn headers(target: &Target) -> Result<Vec<(String, String)>, LvError> {
    let key = media::api_key(target, ID, "ASSEMBLYAI_API_KEY")?;
    Ok(media::with_extra(vec![("authorization".into(), key)], target))
}

fn transcribe(body: &ForwardBody, target: &Target) -> Result<MediaFlow, LvError> {
    let ask = media::transcription_ask(body, ID)?;
    let base = media::base(target, BASE);
    let h = headers(target)?;
    let upload = MediaStep::post(
        format!("{base}/v2/upload"),
        h.clone(),
        MediaBody::Raw { content_type: "application/octet-stream".into(), data: ask.audio.clone() },
    );
    let model = target.model.clone();
    Ok(MediaFlow::new(upload, move |reply| {
        let audio_url = reply.json(ID)?.get("upload_url").and_then(Value::as_str).map(String::from);
        let audio_url = audio_url.ok_or_else(|| media::unreadable(ID))?;
        let mut job = json!({"audio_url": audio_url, "speech_model": model});
        match &ask.language {
            Some(l) => job["language_code"] = json!(l),
            None => job["language_detection"] = json!(true),
        }
        if let Some(p) = &ask.prompt {
            job["prompt"] = json!(p);
        }
        let start = MediaStep::post(format!("{base}/v2/transcript"), h.clone(), MediaBody::Json(job));
        Ok(send(start, move |reply| {
            let id = reply.json(ID)?.get("id").and_then(Value::as_str).map(String::from);
            let id = id.ok_or_else(|| media::unreadable(ID))?;
            Ok(wait(format!("{base}/v2/transcript/{id}"), h, ask))
        }))
    }))
}

/// Polls the transcript until it is done, then gathers what the format needs.
fn wait(url: String, h: Vec<(String, String)>, ask: TranscriptionAsk) -> Next {
    let step = MediaStep::get(url.clone(), h.clone());
    poll(step, move |reply| {
        let v = reply.json(ID)?;
        match v.get("status").and_then(Value::as_str) {
            Some("completed") => {}
            Some("error") => {
                let message = v.get("error").and_then(Value::as_str).unwrap_or("the transcript failed");
                return Err(media::job_failed(ID, message));
            }
            _ => return Ok(wait(url, h, ask)),
        }
        let t = Transcript {
            text: v.get("text").and_then(Value::as_str).unwrap_or_default().to_string(),
            language: v.get("language_code").and_then(Value::as_str).map(String::from),
            duration: v.get("audio_duration").and_then(Value::as_f64),
            words: media::timed_list(v.get("words"), "text", "start", "end", 0.001),
            segments: Vec::new(),
        };
        Ok(match ask.format.as_str() {
            "srt" | "vtt" => {
                let ct = if ask.format == "vtt" { "text/vtt; charset=utf-8" } else { "text/plain; charset=utf-8" };
                send(MediaStep::get(format!("{url}/{}", ask.format), h), move |reply| {
                    Ok(Next::Done(Answer { content_type: ct.into(), body: reply.body }))
                })
            }
            "verbose_json" if ask.segments => send(MediaStep::get(format!("{url}/sentences"), h), move |reply| {
                let s = reply.json(ID)?;
                let t =
                    Transcript { segments: media::timed_list(s.get("sentences"), "text", "start", "end", 0.001), ..t };
                Ok(Next::Done(media::transcript_answer(&t, &ask)))
            }),
            _ => Next::Done(media::transcript_answer(&t, &ask)),
        })
    })
}

impl ProviderAdapter for AssemblyAiAdapter {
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
