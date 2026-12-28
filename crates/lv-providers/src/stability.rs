//! Stability AI images (`/v2beta/stable-image/generate/{ultra,core,sd3}`, a multipart form,
//! answered as JSON with the image's data).
//!
//! The deployment's model picks the endpoint: `ultra` or `stable-image-ultra`, `core` or
//! `stable-image-core`, and any `sd3…` model through `sd3` with the model named. A size becomes the
//! nearest aspect ratio Stability offers. Each image is one call, so `n` above 1 makes `n` calls.
//! The key goes as a bearer token (`STABILITY_API_KEY`).

use std::time::Duration;

use lv_types::{Conversation, LvError, ModelOutput, TransformReport};
use serde_json::Value;

use crate::{
    HttpRequest, ProviderAdapter, StreamParser, Target,
    exec::{FormValue, ForwardBody},
    media::{self, Image, ImageAsk, MediaBody, MediaFlow, MediaKind, MediaStep, Next, send},
};

const ID: &str = "stability";
const BASE: &str = "https://api.stability.ai";
const RATIOS: &[&str] = &["16:9", "1:1", "21:9", "2:3", "3:2", "4:5", "5:4", "9:16", "9:21"];

#[derive(Debug, Default)]
pub struct StabilityAdapter;

fn endpoint(model: &str) -> (&'static str, Option<&str>) {
    let m = model.strip_prefix("stability/").unwrap_or(model);
    match m {
        "ultra" | "stable-image-ultra" => ("ultra", None),
        "core" | "stable-image-core" => ("core", None),
        "sd3" => ("sd3", None),
        other => ("sd3", Some(other)),
    }
}

fn form(ask: &ImageAsk, model: Option<&str>) -> Vec<(String, FormValue)> {
    let text = |k: &str, v: String| (k.to_string(), FormValue::Text(v));
    let mut f = vec![text("prompt", ask.prompt.clone())];
    if let Some((w, h)) = ask.size {
        f.push(text("aspect_ratio", media::nearest_ratio(w, h, RATIOS).into()));
    }
    f.push(text("output_format", ask.output_format.clone().unwrap_or_else(|| "png".into())));
    if let Some(n) = &ask.negative_prompt {
        f.push(text("negative_prompt", n.clone()));
    }
    if let Some(s) = ask.seed {
        f.push(text("seed", s.to_string()));
    }
    if let Some(m) = model {
        f.push(text("model", m.to_string()));
    }
    f
}

fn generate(body: &ForwardBody, target: &Target) -> Result<MediaFlow, LvError> {
    let ask = media::image_ask(body, ID)?;
    let key = media::api_key(target, ID, "STABILITY_API_KEY")?;
    let headers = media::with_extra(
        vec![("authorization".into(), format!("Bearer {key}")), ("accept".into(), "application/json".into())],
        target,
    );
    let (path, model) = endpoint(&target.model);
    let step = MediaStep::post(
        format!("{}/v2beta/stable-image/generate/{path}", media::base(target, BASE)),
        headers,
        MediaBody::Multipart(form(&ask, model)),
    );
    Ok(MediaFlow::new(step.clone(), move |reply| collect(reply, step, ask, Vec::new())))
}

/// Keeps each image and asks again until there are `n`.
fn collect(reply: media::Reply, step: MediaStep, ask: ImageAsk, mut images: Vec<Image>) -> Result<Next, LvError> {
    let v = reply.json(ID)?;
    if let Some(reason) = v.get("finish_reason").and_then(Value::as_str).filter(|r| *r == "CONTENT_FILTERED") {
        return Err(media::job_failed(ID, format!("the image was withheld by content moderation ({reason})")));
    }
    let image = v.get("image").and_then(Value::as_str).ok_or_else(|| media::unreadable(ID))?;
    images.push(Image::B64(image.to_string()));
    if images.len() as u32 >= ask.n {
        return media::deliver_images(ID, images, ask.format);
    }
    Ok(send(step.clone(), move |reply| collect(reply, step, ask, images)))
}

impl ProviderAdapter for StabilityAdapter {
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
            Some(MediaKind::Image) => generate(body, target),
            _ => Err(media::not_served(ID, path, "`/v1/images/generations`")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_pick_endpoints() {
        assert_eq!(endpoint("stable-image-ultra"), ("ultra", None));
        assert_eq!(endpoint("core"), ("core", None));
        assert_eq!(endpoint("sd3.5-large"), ("sd3", Some("sd3.5-large")));
    }
}
