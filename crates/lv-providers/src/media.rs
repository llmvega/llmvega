//! Image and audio requests in OpenAI's shapes (`images/generations`, `audio/speech`,
//! `audio/transcriptions`) for providers that serve APIs of their own.
//!
//! An adapter turns a request into a [`MediaFlow`]: a first call, and what to do with each answer.
//! That may be one call, or several: an upload, a job and its polling, the fetch of a finished
//! image. The executor runs the flow with the deployment's timeout and classifies a failed step as
//! the provider's other errors are. Every answer is in OpenAI's shape, so images are counted and
//! transcriptions timed for pricing as OpenAI's are.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use bytes::Bytes;
use lv_types::{ErrorKind, LvError};
use serde_json::{Map, Value, json};

use crate::exec::{FormValue, ForwardBody};

/// What a step sends.
#[derive(Debug, Clone)]
pub enum MediaBody {
    None,
    Json(Value),
    /// Sent as it is: an upload, or a body that was signed.
    Raw {
        content_type: String,
        data: Bytes,
    },
    Multipart(Vec<(String, FormValue)>),
}

/// One HTTP call of a flow. Headers are complete: a step to another host (a finished image's
/// address) carries none of the provider's credentials.
#[derive(Debug, Clone)]
pub struct MediaStep {
    pub method: reqwest::Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: MediaBody,
}

impl MediaStep {
    pub fn get(url: impl Into<String>, headers: Vec<(String, String)>) -> Self {
        Self { method: reqwest::Method::GET, url: url.into(), headers, body: MediaBody::None }
    }

    pub fn delete(url: impl Into<String>, headers: Vec<(String, String)>) -> Self {
        Self { method: reqwest::Method::DELETE, url: url.into(), headers, body: MediaBody::None }
    }

    pub fn post(url: impl Into<String>, headers: Vec<(String, String)>, body: MediaBody) -> Self {
        Self { method: reqwest::Method::POST, url: url.into(), headers, body }
    }
}

/// A successful answer to a step.
#[derive(Debug, Clone)]
pub struct Reply {
    pub body: Bytes,
    pub content_type: Option<String>,
}

impl Reply {
    /// The answer as JSON, or an error naming the provider.
    pub fn json(&self, provider: &str) -> Result<Value, LvError> {
        serde_json::from_slice(&self.body).map_err(|_| unreadable(provider))
    }
}

/// The finished answer, in OpenAI's shape.
#[derive(Debug, Clone)]
pub struct Answer {
    pub content_type: String,
    pub body: Bytes,
}

/// What follows an answer.
pub type Then = Box<dyn FnOnce(Reply) -> Result<Next, LvError> + Send>;

pub enum Next {
    /// Send this step now.
    Send(MediaStep, Then),
    /// Send this step after a pause: a job is still running.
    Poll(MediaStep, Then),
    Done(Answer),
}

/// A request's calls, from the first.
pub struct MediaFlow {
    pub first: MediaStep,
    pub then: Then,
}

impl MediaFlow {
    pub fn new(first: MediaStep, then: impl FnOnce(Reply) -> Result<Next, LvError> + Send + 'static) -> Self {
        Self { first, then: Box::new(then) }
    }
}

pub fn send(step: MediaStep, then: impl FnOnce(Reply) -> Result<Next, LvError> + Send + 'static) -> Next {
    Next::Send(step, Box::new(then))
}

pub fn poll(step: MediaStep, then: impl FnOnce(Reply) -> Result<Next, LvError> + Send + 'static) -> Next {
    Next::Poll(step, Box::new(then))
}

pub(crate) fn unreadable(provider: &str) -> LvError {
    LvError::new(ErrorKind::ApiConnection, "the provider's answer could not be read").with_provider(provider)
}

pub(crate) fn unsupported(provider: &str, message: impl Into<String>) -> LvError {
    LvError::new(ErrorKind::UnsupportedParams, message).with_provider(provider)
}

/// A job the provider reports as failed.
pub(crate) fn job_failed(provider: &str, message: impl Into<String>) -> LvError {
    let message = message.into();
    let lower = message.to_lowercase();
    let kind = if lower.contains("moderat") || lower.contains("safety") || lower.contains("content") {
        ErrorKind::ContentPolicyViolation
    } else {
        ErrorKind::InternalServer
    };
    LvError::new(kind, message).with_provider(provider)
}

/// Which of the three endpoints a path is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Speech,
    Transcription,
}

impl MediaKind {
    pub fn of(path: &str) -> Option<Self> {
        match path {
            "images/generations" => Some(Self::Image),
            "audio/speech" => Some(Self::Speech),
            "audio/transcriptions" => Some(Self::Transcription),
            _ => None,
        }
    }
}

/// The refusal for a path a media provider does not serve.
pub(crate) fn not_served(provider: &str, path: &str, serves: &str) -> LvError {
    unsupported(provider, format!("provider `{provider}` serves {serves}, not `/v1/{path}`"))
}

/// An error body in any of the shapes these providers use.
pub fn classify(provider: &str, status: u16, retry_after: Option<std::time::Duration>, body: &str) -> LvError {
    let v: Option<Value> = serde_json::from_str(body).ok();
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(String::from);
    let message = v.as_ref().and_then(|v| {
        text(v.pointer("/error/message"))
            .or_else(|| text(v.get("error")))
            .or_else(|| text(v.get("message")))
            .or_else(|| text(v.get("err_msg")))
            .or_else(|| text(v.get("detail")))
            .or_else(|| text(v.pointer("/detail/message")))
            .or_else(|| text(v.pointer("/detail/0/msg")))
            .or_else(|| text(v.pointer("/errors/0")))
            .or_else(|| text(v.pointer("/errors/0/message")))
            .or_else(|| text(v.get("name")))
    });
    let message = message.unwrap_or_else(|| crate::errors::truncate(body));
    let code = v.as_ref().and_then(|v| {
        text(v.pointer("/error/code"))
            .or_else(|| text(v.get("err_code")))
            .or_else(|| text(v.get("error_type")))
            .or_else(|| text(v.pointer("/detail/status")))
            .or_else(|| text(v.get("name")))
    });
    LvError::new(crate::errors::classify(status, &message, code.as_deref()), message)
        .with_provider(provider)
        .with_upstream_status(status)
        .with_retry_after(retry_after)
}

// ---------------------------------------------------------------------------------------------
// Requests

fn json_of<'a>(body: &'a ForwardBody, provider: &str, path: &str) -> Result<&'a Map<String, Value>, LvError> {
    match body {
        ForwardBody::Json(Value::Object(m)) => Ok(m),
        _ => Err(LvError::bad_request(format!("`/v1/{path}` takes a JSON object")).with_provider(provider)),
    }
}

fn text_of(m: &Map<String, Value>, key: &str) -> Option<String> {
    m.get(key).and_then(Value::as_str).map(String::from).filter(|s| !s.is_empty())
}

/// How finished images are given back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Url,
    B64,
}

/// An `images/generations` request.
#[derive(Debug, Clone)]
pub struct ImageAsk {
    pub prompt: String,
    pub n: u32,
    /// Width and height, when a size other than `auto` was asked for.
    pub size: Option<(u32, u32)>,
    pub format: ImageFormat,
    /// `png`, `jpeg` or `webp`.
    pub output_format: Option<String>,
    pub quality: Option<String>,
    pub negative_prompt: Option<String>,
    pub seed: Option<i64>,
}

/// The most images one request may ask for.
pub const MOST_IMAGES: u32 = 10;

pub fn image_ask(body: &ForwardBody, provider: &str) -> Result<ImageAsk, LvError> {
    let m = json_of(body, provider, "images/generations")?;
    let prompt = text_of(m, "prompt")
        .ok_or_else(|| LvError::bad_request("`prompt` is required").with_param("prompt").with_provider(provider))?;
    if m.get("stream").and_then(Value::as_bool) == Some(true) {
        return Err(unsupported(provider, format!("{provider} images are not streamed")).with_param("stream"));
    }
    let n = match m.get("n") {
        None | Some(Value::Null) => 1,
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=u64::from(MOST_IMAGES)).contains(n))
            .ok_or_else(|| LvError::bad_request(format!("`n` must be 1 to {MOST_IMAGES}")).with_param("n"))?
            as u32,
    };
    let size = match text_of(m, "size").as_deref() {
        None | Some("auto") => None,
        Some(s) => Some(
            parse_size(s)
                .ok_or_else(|| LvError::bad_request("`size` must be `auto` or WIDTHxHEIGHT").with_param("size"))?,
        ),
    };
    let format = match text_of(m, "response_format").as_deref() {
        None | Some("url") => ImageFormat::Url,
        Some("b64_json") => ImageFormat::B64,
        Some(_) => {
            return Err(
                LvError::bad_request("`response_format` must be `url` or `b64_json`").with_param("response_format")
            );
        }
    };
    let output_format = text_of(m, "output_format");
    if let Some(f) = output_format.as_deref()
        && !matches!(f, "png" | "jpeg" | "webp")
    {
        return Err(LvError::bad_request("`output_format` must be png, jpeg or webp").with_param("output_format"));
    }
    Ok(ImageAsk {
        prompt,
        n,
        size,
        format,
        output_format,
        quality: text_of(m, "quality").filter(|q| q != "auto"),
        negative_prompt: text_of(m, "negative_prompt"),
        seed: m.get("seed").and_then(Value::as_i64),
    })
}

pub fn parse_size(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.split_once(['x', 'X'])?;
    let (w, h) = (w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?);
    (w > 0 && h > 0 && w <= 16384 && h <= 16384).then_some((w, h))
}

/// Of `ratios` (each `W:H`), the one closest to `w` by `h`.
pub fn nearest_ratio<'a>(w: u32, h: u32, ratios: &[&'a str]) -> &'a str {
    let want = (f64::from(w) / f64::from(h)).ln();
    let of = |r: &str| -> f64 {
        let (a, b) = r.split_once(':').unwrap_or(("1", "1"));
        (a.parse::<f64>().unwrap_or(1.0) / b.parse::<f64>().unwrap_or(1.0)).ln()
    };
    ratios.iter().copied().min_by(|a, b| (of(a) - want).abs().total_cmp(&(of(b) - want).abs())).unwrap_or("1:1")
}

/// An `audio/speech` request.
#[derive(Debug, Clone)]
pub struct SpeechAsk {
    pub input: String,
    pub voice: Option<String>,
    /// `mp3` (OpenAI's default), `opus`, `aac`, `flac`, `wav` or `pcm`.
    pub format: String,
    /// Whether the format was asked for, not taken as the default: a provider that cannot make
    /// MP3 answers a request that named no format in WAV.
    pub format_given: bool,
    pub speed: Option<f64>,
    pub instructions: Option<String>,
}

pub fn speech_ask(body: &ForwardBody, provider: &str) -> Result<SpeechAsk, LvError> {
    let m = json_of(body, provider, "audio/speech")?;
    let input = text_of(m, "input")
        .ok_or_else(|| LvError::bad_request("`input` is required").with_param("input").with_provider(provider))?;
    if text_of(m, "stream_format").is_some_and(|f| f != "audio") {
        return Err(unsupported(provider, format!("{provider} speech is answered whole, not as events"))
            .with_param("stream_format"));
    }
    let format_given = text_of(m, "response_format").is_some();
    let format = text_of(m, "response_format").unwrap_or_else(|| "mp3".into());
    if !matches!(format.as_str(), "mp3" | "opus" | "aac" | "flac" | "wav" | "pcm") {
        return Err(LvError::bad_request("`response_format` must be mp3, opus, aac, flac, wav or pcm")
            .with_param("response_format"));
    }
    Ok(SpeechAsk {
        input,
        voice: text_of(m, "voice"),
        format,
        format_given,
        speed: m.get("speed").and_then(Value::as_f64),
        instructions: text_of(m, "instructions"),
    })
}

/// The content type OpenAI answers speech in each format with.
pub fn audio_content_type(format: &str) -> &'static str {
    match format {
        "mp3" => "audio/mpeg",
        "opus" => "audio/ogg",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        _ => "audio/pcm",
    }
}

/// The refusal for a speech format a provider cannot give.
pub(crate) fn format_refused(provider: &str, format: &str, offered: &str) -> LvError {
    unsupported(provider, format!("{provider} speech cannot be given as `{format}`; ask for {offered}"))
        .with_param("response_format")
}

/// An `audio/transcriptions` request.
#[derive(Debug, Clone)]
pub struct TranscriptionAsk {
    pub filename: String,
    pub content_type: String,
    pub audio: Bytes,
    pub language: Option<String>,
    pub prompt: Option<String>,
    /// `json` (the default), `text`, `verbose_json`, `srt` or `vtt`.
    pub format: String,
    pub words: bool,
    pub segments: bool,
}

pub fn transcription_ask(body: &ForwardBody, provider: &str) -> Result<TranscriptionAsk, LvError> {
    let ForwardBody::Multipart(fields) = body else {
        return Err(LvError::bad_request("`/v1/audio/transcriptions` takes a multipart form").with_provider(provider));
    };
    let text = |name: &str| {
        fields.iter().find_map(|(n, v)| match v {
            FormValue::Text(t) if n == name && !t.is_empty() => Some(t.clone()),
            _ => None,
        })
    };
    let (filename, content_type, audio) = fields
        .iter()
        .find_map(|(n, v)| match v {
            FormValue::File { filename, content_type, data } if n == "file" => {
                Some((filename.clone(), content_type.clone(), data.clone()))
            }
            _ => None,
        })
        .ok_or_else(|| LvError::bad_request("`file` is required").with_param("file").with_provider(provider))?;
    let content_type = content_type
        .filter(|c| c != "application/octet-stream")
        .unwrap_or_else(|| audio_type_of(&filename).to_string());
    let format = text("response_format").unwrap_or_else(|| "json".into());
    if !matches!(format.as_str(), "json" | "text" | "verbose_json" | "srt" | "vtt") {
        return Err(LvError::bad_request("`response_format` must be json, text, verbose_json, srt or vtt")
            .with_param("response_format"));
    }
    let granularities: Vec<String> = fields
        .iter()
        .filter_map(|(n, v)| match v {
            FormValue::Text(t) if n == "timestamp_granularities[]" || n == "timestamp_granularities" => Some(t.clone()),
            _ => None,
        })
        .collect();
    let words = granularities.iter().any(|g| g == "word");
    // OpenAI gives segments unless only words were asked for.
    let segments = granularities.is_empty() || granularities.iter().any(|g| g == "segment");
    Ok(TranscriptionAsk {
        filename,
        content_type,
        audio,
        language: text("language"),
        prompt: text("prompt"),
        format,
        words,
        segments,
    })
}

/// A content type from a file's name, for uploads sent without one.
pub fn audio_type_of(filename: &str) -> &'static str {
    let ext = filename.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "mp3" | "mpga" | "mpeg" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" | "mp4" => "audio/mp4",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "webm" => "audio/webm",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------------------------
// Answers

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A finished image.
#[derive(Debug, Clone, PartialEq)]
pub enum Image {
    Url(String),
    B64(String),
}

fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// The images in OpenAI's shape. Those asked for as `b64_json` but given by address are fetched
/// first, without the provider's credentials; those given only as data stay data, whatever was
/// asked for, as OpenAI's own newer models answer.
pub fn deliver_images(provider: &'static str, mut images: Vec<Image>, format: ImageFormat) -> Result<Next, LvError> {
    if format == ImageFormat::B64
        && let Some(at) = images.iter().position(|i| matches!(i, Image::Url(_)))
    {
        let Image::Url(url) = &images[at] else { unreachable!() };
        if let Some(data) = url.strip_prefix("data:").and_then(|d| d.split_once(";base64,")).map(|(_, d)| d) {
            images[at] = Image::B64(data.to_string());
            return deliver_images(provider, images, format);
        }
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(unreadable(provider));
        }
        let step = MediaStep::get(url.clone(), Vec::new());
        return Ok(send(step, move |reply| {
            images[at] = Image::B64(b64(&reply.body));
            deliver_images(provider, images, format)
        }));
    }
    let data: Vec<Value> = images
        .into_iter()
        .map(|i| match i {
            Image::Url(u) => json!({"url": u}),
            Image::B64(d) => json!({"b64_json": d}),
        })
        .collect();
    Ok(Next::Done(json_answer(&json!({"created": now_secs(), "data": data}))))
}

pub fn json_answer(v: &Value) -> Answer {
    Answer { content_type: "application/json".into(), body: Bytes::from(serde_json::to_vec(v).unwrap_or_default()) }
}

pub fn audio_answer(format: &str, body: Bytes) -> Answer {
    Answer { content_type: audio_content_type(format).into(), body }
}

/// 16-bit little-endian PCM as a WAV file.
pub fn wav(pcm: &[u8], rate: u32, channels: u16) -> Bytes {
    let block = channels * 2;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * u32::from(block)).to_le_bytes());
    out.extend_from_slice(&block.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    out.extend_from_slice(pcm);
    Bytes::from(out)
}

/// A timed piece of a transcript, in seconds.
#[derive(Debug, Clone, PartialEq)]
pub struct Timed {
    pub text: String,
    pub start: f64,
    pub end: f64,
}

/// A transcript, as a provider gave it.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    pub text: String,
    pub language: Option<String>,
    /// The audio's length in seconds, which transcription is priced by.
    pub duration: Option<f64>,
    pub words: Vec<Timed>,
    pub segments: Vec<Timed>,
}

impl Transcript {
    /// The length, or else where the last word ends.
    fn seconds(&self) -> f64 {
        self.duration
            .or_else(|| self.segments.last().map(|s| s.end))
            .or_else(|| self.words.last().map(|w| w.end))
            .unwrap_or(0.0)
    }

    /// Segments as given, or sentences made from the words.
    fn segments_or_sentences(&self) -> Vec<Timed> {
        if !self.segments.is_empty() {
            return self.segments.clone();
        }
        let mut out = Vec::new();
        let mut current: Option<Timed> = None;
        for w in &self.words {
            let c = current.get_or_insert_with(|| Timed { text: String::new(), start: w.start, end: w.end });
            if !c.text.is_empty() {
                c.text.push(' ');
            }
            c.text.push_str(w.text.trim());
            c.end = w.end;
            let ends = w.text.trim_end().ends_with(['.', '?', '!']) || c.end - c.start >= 10.0;
            if ends {
                out.extend(current.take());
            }
        }
        out.extend(current);
        if out.is_empty() && !self.text.is_empty() {
            out.push(Timed { text: self.text.clone(), start: 0.0, end: self.seconds() });
        }
        out
    }
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn timestamp(seconds: f64, comma: bool) -> String {
    let ms = (seconds.max(0.0) * 1000.0).round() as u64;
    let (h, m, s, ms) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
    format!("{h:02}:{m:02}:{s:02}{}{ms:03}", if comma { ',' } else { '.' })
}

/// The transcript in the format asked for. `json` carries the seconds as OpenAI's newer models
/// do (`usage.seconds`), and `verbose_json` its `duration`, which is what is priced.
pub fn transcript_answer(t: &Transcript, ask: &TranscriptionAsk) -> Answer {
    let seconds = round3(t.seconds());
    let text_answer = |body: String, ct: &str| Answer { content_type: ct.into(), body: Bytes::from(body) };
    match ask.format.as_str() {
        "text" => text_answer(format!("{}\n", t.text), "text/plain; charset=utf-8"),
        "srt" => {
            let cues: Vec<String> = t
                .segments_or_sentences()
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    format!(
                        "{}\n{} --> {}\n{}\n",
                        i + 1,
                        timestamp(s.start, true),
                        timestamp(s.end, true),
                        s.text.trim()
                    )
                })
                .collect();
            text_answer(cues.join("\n"), "text/plain; charset=utf-8")
        }
        "vtt" => {
            let mut out = String::from("WEBVTT\n\n");
            for s in t.segments_or_sentences() {
                out.push_str(&format!(
                    "{} --> {}\n{}\n\n",
                    timestamp(s.start, false),
                    timestamp(s.end, false),
                    s.text.trim()
                ));
            }
            text_answer(out, "text/vtt; charset=utf-8")
        }
        "verbose_json" => {
            let mut v = json!({
                "task": "transcribe",
                "language": t.language.clone().unwrap_or_default(),
                "duration": seconds,
                "text": t.text,
            });
            if ask.words {
                v["words"] = t
                    .words
                    .iter()
                    .map(|w| json!({"word": w.text.trim(), "start": round3(w.start), "end": round3(w.end)}))
                    .collect();
            }
            if ask.segments {
                v["segments"] = t
                    .segments_or_sentences()
                    .iter()
                    .enumerate()
                    .map(|(i, s)| {
                        json!({"id": i, "seek": 0, "start": round3(s.start), "end": round3(s.end), "text": s.text,
                            "tokens": [], "temperature": 0.0, "avg_logprob": 0.0, "compression_ratio": 0.0, "no_speech_prob": 0.0})
                    })
                    .collect();
            }
            json_answer(&v)
        }
        _ => json_answer(&json!({"text": t.text, "usage": {"type": "duration", "seconds": seconds}})),
    }
}

/// Words as `(text, start, end)` from a list of objects with those fields, `scale` turning their
/// times into seconds.
pub fn timed_list(list: Option<&Value>, text: &str, start: &str, end: &str, scale: f64) -> Vec<Timed> {
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|w| {
            Some(Timed {
                text: w.get(text)?.as_str()?.to_string(),
                start: w.get(start)?.as_f64()? * scale,
                end: w.get(end)?.as_f64()? * scale,
            })
        })
        .collect()
}

/// For providers that serve only images or audio: the chat they do not serve.
pub(crate) fn no_chat(provider: &str) -> LvError {
    unsupported(provider, format!("provider `{provider}` serves images or audio, not chat"))
}

/// A stream parser for providers that never stream chat.
pub(crate) struct NoStream;

impl crate::StreamParser for NoStream {
    fn parse(&mut self, _event: &lv_http::SseEvent) -> Result<Option<Vec<lv_types::OutputDelta>>, LvError> {
        Ok(None)
    }
}

/// The API key of a deployment, or else the provider's environment variable.
pub(crate) fn api_key(target: &crate::Target, provider: &str, env: &str) -> Result<String, LvError> {
    crate::resolve_api_key(target, Some(env)).ok_or_else(|| {
        LvError::new(ErrorKind::Authentication, format!("no API key for `{provider}`: set `api_key` or {env}"))
            .with_provider(provider)
    })
}

/// The deployment's base address, or the provider's own.
pub(crate) fn base(target: &crate::Target, default: &str) -> String {
    target
        .api_base
        .clone()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| default.into())
        .trim_end_matches('/')
        .to_string()
}

/// The deployment's own headers after `headers`.
pub(crate) fn with_extra(mut headers: Vec<(String, String)>, target: &crate::Target) -> Vec<(String, String)> {
    headers.extend(target.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(fields: &[(&str, &str)]) -> ForwardBody {
        let mut f: Vec<(String, FormValue)> =
            fields.iter().map(|(k, v)| ((*k).to_string(), FormValue::Text((*v).to_string()))).collect();
        f.push((
            "file".into(),
            FormValue::File { filename: "a.wav".into(), content_type: None, data: Bytes::from_static(b"RIFF") },
        ));
        ForwardBody::Multipart(f)
    }

    #[test]
    fn reads_requests() {
        let a = image_ask(
            &ForwardBody::Json(json!({"prompt": "a cat", "n": 2, "size": "1792x1024", "response_format": "b64_json"})),
            "x",
        )
        .unwrap();
        assert_eq!((a.n, a.size, a.format), (2, Some((1792, 1024)), ImageFormat::B64));
        assert!(image_ask(&ForwardBody::Json(json!({"prompt": "a", "n": 11})), "x").is_err());
        assert!(image_ask(&ForwardBody::Json(json!({"prompt": "a", "stream": true})), "x").is_err());
        let s = speech_ask(&ForwardBody::Json(json!({"input": "hi", "voice": "v"})), "x").unwrap();
        assert_eq!(s.format, "mp3");
        assert!(speech_ask(&ForwardBody::Json(json!({"input": "hi", "stream_format": "sse"})), "x").is_err());
        let t = transcription_ask(
            &form(&[("response_format", "verbose_json"), ("timestamp_granularities[]", "word")]),
            "x",
        )
        .unwrap();
        assert_eq!(t.content_type, "audio/wav");
        assert!(t.words && !t.segments);
    }

    #[test]
    fn ratios_and_wav() {
        assert_eq!(nearest_ratio(1792, 1024, &["1:1", "16:9", "4:3", "9:16"]), "16:9");
        assert_eq!(nearest_ratio(1024, 1024, &["16:9", "1:1"]), "1:1");
        let w = wav(&[0, 0, 1, 0], 24000, 1);
        assert_eq!(&w[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(w[24..28].try_into().unwrap()), 24000);
        assert_eq!(w.len(), 48);
    }

    #[test]
    fn transcripts_in_every_format() {
        let t = Transcript {
            text: "Hello there. Bye.".into(),
            language: Some("en".into()),
            duration: Some(2.5),
            words: vec![
                Timed { text: "Hello".into(), start: 0.0, end: 0.4 },
                Timed { text: "there.".into(), start: 0.5, end: 1.0 },
                Timed { text: "Bye.".into(), start: 1.5, end: 2.0 },
            ],
            segments: vec![],
        };
        let mut ask = transcription_ask(&form(&[]), "x").unwrap();
        let v: Value = serde_json::from_slice(&transcript_answer(&t, &ask).body).unwrap();
        assert_eq!(v, json!({"text": "Hello there. Bye.", "usage": {"type": "duration", "seconds": 2.5}}));
        ask.format = "verbose_json".into();
        let v: Value = serde_json::from_slice(&transcript_answer(&t, &ask).body).unwrap();
        assert_eq!(v["duration"], 2.5);
        assert_eq!(v["segments"][0]["text"], "Hello there.");
        assert_eq!(v["segments"][1]["start"], 1.5);
        ask.format = "srt".into();
        let srt = String::from_utf8(transcript_answer(&t, &ask).body.to_vec()).unwrap();
        assert!(srt.starts_with("1\n00:00:00,000 --> 00:00:01,000\nHello there.\n"), "{srt}");
        ask.format = "vtt".into();
        let vtt = String::from_utf8(transcript_answer(&t, &ask).body.to_vec()).unwrap();
        assert!(vtt.contains("00:00:01.500 --> 00:00:02.000\nBye."), "{vtt}");
    }

    #[test]
    fn images_given_by_address_are_fetched_for_b64() {
        let next =
            deliver_images("p", vec![Image::Url("data:image/png;base64,QUJD".into())], ImageFormat::B64).unwrap();
        let Next::Done(a) = next else { panic!("data URLs need no fetch") };
        let v: Value = serde_json::from_slice(&a.body).unwrap();
        assert_eq!(v["data"][0]["b64_json"], "QUJD");
        let next = deliver_images("p", vec![Image::Url("https://cdn/x.png".into())], ImageFormat::B64).unwrap();
        let Next::Send(step, then) = next else { panic!("a fetch") };
        assert!(step.headers.is_empty() && step.url == "https://cdn/x.png");
        let Next::Done(a) = then(Reply { body: Bytes::from_static(b"ABC"), content_type: None }).unwrap() else {
            panic!()
        };
        let v: Value = serde_json::from_slice(&a.body).unwrap();
        assert_eq!(v["data"][0]["b64_json"], "QUJD");
        let Next::Done(a) = deliver_images("p", vec![Image::Url("https://cdn/x".into())], ImageFormat::Url).unwrap()
        else {
            panic!()
        };
        assert!(String::from_utf8_lossy(&a.body).contains("https://cdn/x"));
    }

    #[test]
    fn error_shapes() {
        for (body, want) in [
            (r#"{"err_code":"INVALID_AUTH","err_msg":"bad key"}"#, "bad key"),
            (r#"{"detail":{"status":"invalid_api_key","message":"no"}}"#, "no"),
            (r#"{"error":"oops"}"#, "oops"),
            (r#"{"name":"bad_request","errors":["prompt: required"]}"#, "prompt: required"),
            (r#"{"detail":[{"msg":"field required"}]}"#, "field required"),
        ] {
            assert_eq!(classify("p", 400, None, body).message, want);
        }
        assert_eq!(classify("p", 401, None, "{}").kind, ErrorKind::Authentication);
    }
}
