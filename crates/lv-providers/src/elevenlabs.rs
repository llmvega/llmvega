//! ElevenLabs: speech (`/v1/text-to-speech/{voice}`) and transcription (`/v1/speech-to-text`).
//!
//! The deployment's model is an ElevenLabs model (`eleven_multilingual_v2`, `scribe_v1`); a
//! request's `voice` is an ElevenLabs voice ID. The key goes as `xi-api-key`
//! (`ELEVENLABS_API_KEY`). WAV is made here from 24 kHz PCM; AAC and FLAC are refused.
//! Transcripts give no length, so the end of the last word stands for it.

use std::time::Duration;

use lv_types::{Conversation, LvError, ModelOutput, TransformReport};
use serde_json::{Value, json};

use crate::{
    HttpRequest, ProviderAdapter, StreamParser, Target,
    exec::{FormValue, ForwardBody},
    media::{self, MediaBody, MediaFlow, MediaKind, MediaStep, Next, Timed, Transcript},
};

const ID: &str = "elevenlabs";
const BASE: &str = "https://api.elevenlabs.io";

#[derive(Debug, Default)]
pub struct ElevenLabsAdapter;

fn headers(target: &Target) -> Result<Vec<(String, String)>, LvError> {
    let key = media::api_key(target, ID, "ELEVENLABS_API_KEY")?;
    Ok(media::with_extra(vec![("xi-api-key".into(), key)], target))
}

fn speak(body: &ForwardBody, target: &Target) -> Result<MediaFlow, LvError> {
    let ask = media::speech_ask(body, ID)?;
    let voice = ask.voice.clone().ok_or_else(|| {
        LvError::bad_request("`voice` is required: an ElevenLabs voice ID").with_param("voice").with_provider(ID)
    })?;
    let output = match ask.format.as_str() {
        "mp3" => "mp3_44100_128",
        "opus" => "opus_48000_128",
        "wav" | "pcm" => "pcm_24000",
        other => return Err(media::format_refused(ID, other, "mp3, opus, wav or pcm")),
    };
    let mut req = json!({"text": ask.input, "model_id": target.model});
    if let Some(speed) = ask.speed {
        req["voice_settings"] = json!({"speed": speed});
    }
    let url = format!(
        "{}/v1/text-to-speech/{}?output_format={output}",
        media::base(target, BASE),
        crate::sigv4::uri_encode(&voice, false)
    );
    let format = ask.format.clone();
    Ok(MediaFlow::new(MediaStep::post(url, headers(target)?, MediaBody::Json(req)), move |reply| {
        let body = if format == "wav" { media::wav(&reply.body, 24000, 1) } else { reply.body };
        Ok(Next::Done(media::audio_answer(&format, body)))
    }))
}

fn transcribe(body: &ForwardBody, target: &Target) -> Result<MediaFlow, LvError> {
    let ask = media::transcription_ask(body, ID)?;
    let mut form = vec![
        ("model_id".to_string(), FormValue::Text(target.model.clone())),
        ("timestamps_granularity".to_string(), FormValue::Text("word".into())),
        (
            "file".to_string(),
            FormValue::File {
                filename: ask.filename.clone(),
                content_type: Some(ask.content_type.clone()),
                data: ask.audio.clone(),
            },
        ),
    ];
    if let Some(l) = &ask.language {
        form.push(("language_code".into(), FormValue::Text(l.clone())));
    }
    let url = format!("{}/v1/speech-to-text", media::base(target, BASE));
    Ok(MediaFlow::new(MediaStep::post(url, headers(target)?, MediaBody::Multipart(form)), move |reply| {
        let v = reply.json(ID)?;
        // Spacing and sound events are listed among the words.
        let words: Vec<Timed> = v
            .get("words")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|w| w.get("type").and_then(Value::as_str).is_none_or(|t| t == "word"))
            .filter_map(|w| {
                Some(Timed {
                    text: w.get("text")?.as_str()?.to_string(),
                    start: w.get("start")?.as_f64()?,
                    end: w.get("end")?.as_f64()?,
                })
            })
            .collect();
        let t = Transcript {
            text: v.get("text").and_then(Value::as_str).unwrap_or_default().to_string(),
            language: v.get("language_code").and_then(Value::as_str).map(String::from),
            duration: None,
            words,
            segments: Vec::new(),
        };
        Ok(Next::Done(media::transcript_answer(&t, &ask)))
    }))
}

impl ProviderAdapter for ElevenLabsAdapter {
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
            Some(MediaKind::Speech) => speak(body, target),
            Some(MediaKind::Transcription) => transcribe(body, target),
            _ => Err(media::not_served(ID, path, "`/v1/audio/speech` and `/v1/audio/transcriptions`")),
        })
    }
}
