//! Deepgram: transcription (`/v1/listen`, the audio sent as it is) and speech (`/v1/speak`).
//!
//! The deployment's model is a Deepgram model: `nova-3` and the like to transcribe, an Aura voice
//! (`aura-2-thalia-en`) to speak, in which case a request's `voice` naming another Aura voice is
//! used instead. The key goes as `Authorization: Token <key>` (`DEEPGRAM_API_KEY`).

use std::time::Duration;

use lv_types::{Conversation, LvError, ModelOutput, TransformReport};
use serde_json::{Value, json};

use crate::{
    HttpRequest, ProviderAdapter, StreamParser, Target,
    exec::ForwardBody,
    media::{self, MediaBody, MediaFlow, MediaKind, MediaStep, Next, Timed, Transcript},
};

const ID: &str = "deepgram";
const BASE: &str = "https://api.deepgram.com";

#[derive(Debug, Default)]
pub struct DeepgramAdapter;

fn headers(target: &Target) -> Result<Vec<(String, String)>, LvError> {
    let key = media::api_key(target, ID, "DEEPGRAM_API_KEY")?;
    Ok(media::with_extra(vec![("authorization".into(), format!("Token {key}"))], target))
}

fn query(pairs: &[(&str, String)]) -> String {
    pairs.iter().map(|(k, v)| format!("{k}={}", crate::sigv4::uri_encode(v, false))).collect::<Vec<_>>().join("&")
}

fn transcribe(body: &ForwardBody, target: &Target) -> Result<MediaFlow, LvError> {
    let ask = media::transcription_ask(body, ID)?;
    let mut q = vec![("model", target.model.clone()), ("smart_format", "true".into()), ("punctuate", "true".into())];
    match &ask.language {
        Some(l) => q.push(("language", l.clone())),
        None => q.push(("detect_language", "true".into())),
    }
    if ask.format != "json" && ask.format != "text" {
        q.push(("utterances", "true".into()));
    }
    let url = format!("{}/v1/listen?{}", media::base(target, BASE), query(&q));
    let step = MediaStep::post(
        url,
        headers(target)?,
        MediaBody::Raw { content_type: ask.content_type.clone(), data: ask.audio.clone() },
    );
    Ok(MediaFlow::new(step, move |reply| {
        let v = reply.json(ID)?;
        let channel = v.pointer("/results/channels/0");
        let alt = channel.and_then(|c| c.pointer("/alternatives/0"));
        let words: Vec<Timed> = alt
            .and_then(|a| a.get("words"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|w| {
                let text = w.get("punctuated_word").or_else(|| w.get("word"))?.as_str()?;
                Some(Timed { text: text.into(), start: w.get("start")?.as_f64()?, end: w.get("end")?.as_f64()? })
            })
            .collect();
        let t = Transcript {
            text: alt.and_then(|a| a.get("transcript")).and_then(Value::as_str).unwrap_or_default().to_string(),
            language: channel
                .and_then(|c| c.get("detected_language"))
                .and_then(Value::as_str)
                .map(String::from)
                .or(ask.language.clone()),
            duration: v.pointer("/metadata/duration").and_then(Value::as_f64),
            words,
            segments: media::timed_list(v.pointer("/results/utterances"), "transcript", "start", "end", 1.0),
        };
        Ok(Next::Done(media::transcript_answer(&t, &ask)))
    }))
}

fn speak(body: &ForwardBody, target: &Target) -> Result<MediaFlow, LvError> {
    let ask = media::speech_ask(body, ID)?;
    let model = ask.voice.clone().filter(|v| v.starts_with("aura")).unwrap_or_else(|| target.model.clone());
    let mut q = vec![("model", model)];
    let (encoding, container, rate): (&str, Option<&str>, Option<&str>) = match ask.format.as_str() {
        "mp3" => ("mp3", None, None),
        "opus" => ("opus", Some("ogg"), None),
        "aac" => ("aac", None, None),
        "flac" => ("flac", None, None),
        "wav" => ("linear16", Some("wav"), Some("24000")),
        _ => ("linear16", Some("none"), Some("24000")),
    };
    q.push(("encoding", encoding.into()));
    if let Some(c) = container {
        q.push(("container", c.into()));
    }
    if let Some(r) = rate {
        q.push(("sample_rate", r.into()));
    }
    let url = format!("{}/v1/speak?{}", media::base(target, BASE), query(&q));
    let step = MediaStep::post(url, headers(target)?, MediaBody::Json(json!({"text": ask.input})));
    let format = ask.format.clone();
    Ok(MediaFlow::new(step, move |reply| Ok(Next::Done(media::audio_answer(&format, reply.body)))))
}

impl ProviderAdapter for DeepgramAdapter {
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
            Some(MediaKind::Speech) => speak(body, target),
            _ => Err(media::not_served(ID, path, "`/v1/audio/transcriptions` and `/v1/audio/speech`")),
        })
    }
}
