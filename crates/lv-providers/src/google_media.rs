//! Google's images and speech, for the Gemini API and Vertex AI alike: Imagen models through
//! `:predict`, Gemini image models and Gemini speech (TTS) models through `:generateContent`.
//!
//! Which a deployment is comes from its model's name: `imagen…`, a name with `tts`, or a name with
//! `image`. Imagen takes `n` (up to 4) in one call; a Gemini image model makes one image a call.
//! A size becomes the nearest aspect ratio the model offers. Speech comes back as 24 kHz PCM,
//! given as it is for `pcm` or as WAV (also when no format was asked for); other formats are
//! refused. A request's `voice` is one of Google's voices (`Kore` when none is named) and its
//! `instructions` lead the text, as Google's own examples do (`Say cheerfully: …`).

use serde_json::{Value, json};

use lv_types::{ErrorKind, LvError};

use crate::{
    exec::ForwardBody,
    media::{self, Image, ImageAsk, MediaBody, MediaFlow, MediaKind, MediaStep, Next, send},
};

const IMAGEN_RATIOS: &[&str] = &["1:1", "3:4", "4:3", "9:16", "16:9"];
const GEMINI_RATIOS: &[&str] = &["1:1", "2:3", "3:2", "3:4", "4:3", "4:5", "5:4", "9:16", "16:9", "21:9"];
const MOST_IMAGEN: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Imagen,
    GeminiImage,
    Speech,
    Other,
}

fn family(model: &str) -> Family {
    let m = model.rsplit('/').next().unwrap_or(model).to_ascii_lowercase();
    if m.starts_with("imagen") {
        Family::Imagen
    } else if m.contains("tts") {
        Family::Speech
    } else if m.contains("image") {
        Family::GeminiImage
    } else {
        Family::Other
    }
}

/// The flow for `path`, or `None` where the model serves no images or speech (the request is then
/// refused as unsupported). `url` gives the address of an action (`predict`, `generateContent`).
pub(crate) fn flow(
    provider: &'static str,
    path: &str,
    body: &ForwardBody,
    model: &str,
    url: impl Fn(&str) -> Result<String, LvError>,
    headers: Vec<(String, String)>,
) -> Option<Result<MediaFlow, LvError>> {
    let fam = family(model);
    let flow = match (MediaKind::of(path)?, fam) {
        (MediaKind::Image, Family::Imagen) => imagen(provider, body, &url, headers),
        (MediaKind::Image, Family::GeminiImage) => gemini_image(provider, body, &url, headers),
        (MediaKind::Speech, Family::Speech) => speech(provider, body, &url, headers),
        (kind, _) => {
            let what = match kind {
                MediaKind::Image => "an Imagen or Gemini image model",
                MediaKind::Speech => "a Gemini speech (TTS) model",
                MediaKind::Transcription => return None,
            };
            Err(media::unsupported(provider, format!("`{model}` is not {what}, which `/v1/{path}` needs")))
        }
    };
    Some(flow)
}

fn imagen(
    provider: &'static str,
    body: &ForwardBody,
    url: &impl Fn(&str) -> Result<String, LvError>,
    headers: Vec<(String, String)>,
) -> Result<MediaFlow, LvError> {
    let ask = media::image_ask(body, provider)?;
    if ask.n > MOST_IMAGEN {
        return Err(
            LvError::bad_request(format!("Imagen makes at most {MOST_IMAGEN} images a request")).with_param("n")
        );
    }
    let mut parameters = json!({"sampleCount": ask.n});
    if let Some((w, h)) = ask.size {
        parameters["aspectRatio"] = json!(media::nearest_ratio(w, h, IMAGEN_RATIOS));
    }
    if let Some(n) = &ask.negative_prompt {
        parameters["negativePrompt"] = json!(n);
    }
    if let Some(f) = &ask.output_format {
        parameters["outputOptions"] = json!({"mimeType": format!("image/{f}")});
    }
    let req = json!({"instances": [{"prompt": ask.prompt}], "parameters": parameters});
    let step = MediaStep::post(url("predict")?, headers, MediaBody::Json(req));
    Ok(MediaFlow::new(step, move |reply| {
        let v = reply.json(provider)?;
        let images: Vec<Image> = v
            .get("predictions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| p.get("bytesBase64Encoded").and_then(Value::as_str))
            .map(|d| Image::B64(d.to_string()))
            .collect();
        if images.is_empty() {
            return Err(LvError::new(
                ErrorKind::ContentPolicyViolation,
                "every image was withheld by Imagen's safety filters",
            )
            .with_provider(provider));
        }
        media::deliver_images(provider, images, ask.format)
    }))
}

/// The inline data of the first part that has it, and its type.
fn inline_data(v: &Value) -> Option<(String, String)> {
    v.pointer("/candidates/0/content/parts")?.as_array()?.iter().find_map(|p| {
        let d = p.get("inlineData").or_else(|| p.get("inline_data"))?;
        let mime = d.get("mimeType").or_else(|| d.get("mime_type")).and_then(Value::as_str).unwrap_or_default();
        Some((d.get("data")?.as_str()?.to_string(), mime.to_string()))
    })
}

/// Why Gemini gave nothing back.
fn withheld(provider: &str, v: &Value) -> LvError {
    let reason = v
        .pointer("/promptFeedback/blockReason")
        .or_else(|| v.pointer("/candidates/0/finishReason"))
        .and_then(Value::as_str)
        .unwrap_or("no reason given");
    let kind = if reason == "STOP" { ErrorKind::ApiConnection } else { ErrorKind::ContentPolicyViolation };
    LvError::new(kind, format!("the model gave no image or audio back ({reason})")).with_provider(provider)
}

fn gemini_image(
    provider: &'static str,
    body: &ForwardBody,
    url: &impl Fn(&str) -> Result<String, LvError>,
    headers: Vec<(String, String)>,
) -> Result<MediaFlow, LvError> {
    let ask = media::image_ask(body, provider)?;
    let mut config = json!({"responseModalities": ["TEXT", "IMAGE"]});
    if let Some((w, h)) = ask.size {
        config["imageConfig"] = json!({"aspectRatio": media::nearest_ratio(w, h, GEMINI_RATIOS)});
    }
    let req = json!({"contents": [{"role": "user", "parts": [{"text": ask.prompt}]}], "generationConfig": config});
    let step = MediaStep::post(url("generateContent")?, headers, MediaBody::Json(req));
    Ok(MediaFlow::new(step.clone(), move |reply| collect(provider, reply, step, ask, Vec::new())))
}

fn collect(
    provider: &'static str,
    reply: media::Reply,
    step: MediaStep,
    ask: ImageAsk,
    mut images: Vec<Image>,
) -> Result<Next, LvError> {
    let v = reply.json(provider)?;
    let (data, _) = inline_data(&v).ok_or_else(|| withheld(provider, &v))?;
    images.push(Image::B64(data));
    if images.len() as u32 >= ask.n {
        return media::deliver_images(provider, images, ask.format);
    }
    Ok(send(step.clone(), move |reply| collect(provider, reply, step, ask, images)))
}

fn speech(
    provider: &'static str,
    body: &ForwardBody,
    url: &impl Fn(&str) -> Result<String, LvError>,
    headers: Vec<(String, String)>,
) -> Result<MediaFlow, LvError> {
    let ask = media::speech_ask(body, provider)?;
    let format = match ask.format.as_str() {
        "wav" | "pcm" => ask.format.clone(),
        _ if !ask.format_given => "wav".to_string(),
        other => return Err(media::format_refused(provider, other, "wav or pcm")),
    };
    let text = match &ask.instructions {
        Some(i) => format!("{i}: {}", ask.input),
        None => ask.input.clone(),
    };
    let voice = ask.voice.clone().unwrap_or_else(|| "Kore".into());
    let req = json!({
        "contents": [{"role": "user", "parts": [{"text": text}]}],
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": {"voiceConfig": {"prebuiltVoiceConfig": {"voiceName": voice}}}
        }
    });
    let step = MediaStep::post(url("generateContent")?, headers, MediaBody::Json(req));
    Ok(MediaFlow::new(step, move |reply| {
        let v = reply.json(provider)?;
        let (data, mime) = inline_data(&v).ok_or_else(|| withheld(provider, &v))?;
        let pcm = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)
            .map_err(|_| media::unreadable(provider))?;
        let rate =
            mime.split(';').find_map(|p| p.trim().strip_prefix("rate=")).and_then(|r| r.parse().ok()).unwrap_or(24000);
        let body = if format == "wav" { media::wav(&pcm, rate, 1) } else { pcm.into() };
        Ok(Next::Done(media::audio_answer(&format, body)))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(action: &str) -> Result<String, LvError> {
        Ok(format!("https://g/models/m:{action}"))
    }

    #[test]
    fn families_by_name() {
        assert_eq!(family("imagen-4.0-generate-001"), Family::Imagen);
        assert_eq!(family("gemini-2.5-flash-image"), Family::GeminiImage);
        assert_eq!(family("gemini-2.5-flash-preview-tts"), Family::Speech);
        assert_eq!(family("gemini-2.5-pro"), Family::Other);
        let refused = flow(
            "gemini",
            "images/generations",
            &ForwardBody::Json(json!({"prompt": "p"})),
            "gemini-2.5-pro",
            url,
            vec![],
        );
        assert_eq!(refused.unwrap().err().unwrap().kind, ErrorKind::UnsupportedParams);
        assert!(
            flow("gemini", "audio/transcriptions", &ForwardBody::Json(json!({})), "gemini-2.5-pro", url, vec![])
                .is_none()
        );
    }

    #[test]
    fn imagen_request_and_answer() {
        let body =
            ForwardBody::Json(json!({"prompt": "a fox", "n": 2, "size": "1792x1024", "response_format": "b64_json"}));
        let f =
            flow("vertex_ai", "images/generations", &body, "imagen-4.0-generate-001", url, vec![]).unwrap().unwrap();
        assert_eq!(f.first.url, "https://g/models/m:predict");
        let MediaBody::Json(sent) = &f.first.body else { panic!() };
        assert_eq!(sent["parameters"], json!({"sampleCount": 2, "aspectRatio": "16:9"}));
        let reply = media::Reply {
            body: serde_json::to_vec(&json!({"predictions": [{"bytesBase64Encoded": "QQ==", "mimeType": "image/png"}, {"raiFilteredReason": "x"}]}))
                .unwrap()
                .into(),
            content_type: None,
        };
        let Next::Done(a) = (f.then)(reply).unwrap() else { panic!() };
        let v: Value = serde_json::from_slice(&a.body).unwrap();
        assert_eq!(v["data"], json!([{"b64_json": "QQ=="}]));
    }

    #[test]
    fn speech_defaults_to_wav() {
        let body = ForwardBody::Json(json!({"input": "hello", "voice": "Puck", "instructions": "Say warmly"}));
        let f = flow("gemini", "audio/speech", &body, "gemini-2.5-flash-preview-tts", url, vec![]).unwrap().unwrap();
        let MediaBody::Json(sent) = &f.first.body else { panic!() };
        assert_eq!(sent["contents"][0]["parts"][0]["text"], "Say warmly: hello");
        let reply = media::Reply {
            body: serde_json::to_vec(&json!({"candidates": [{"content": {"parts": [{"inlineData": {"mimeType": "audio/L16;codec=pcm;rate=24000", "data": "AAABAA=="}}]}}]}))
                .unwrap()
                .into(),
            content_type: None,
        };
        let Next::Done(a) = (f.then)(reply).unwrap() else { panic!() };
        assert_eq!(a.content_type, "audio/wav");
        assert_eq!(a.body.len(), 48);
        let mp3 = ForwardBody::Json(json!({"input": "hello", "response_format": "mp3"}));
        assert!(flow("gemini", "audio/speech", &mp3, "gemini-2.5-flash-preview-tts", url, vec![]).unwrap().is_err());
    }
}
