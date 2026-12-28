//! fal.ai images, through its synchronous endpoint (`https://fal.run/{model}`).
//!
//! The deployment's model is fal's model path (`fal-ai/flux/dev`, `fal-ai/recraft-v3`). A size is
//! sent as `image_size` with its width and height, and `n` as `num_images`. Images come back by
//! address, or as data when `b64_json` is asked for (`sync_mode`). The key goes as
//! `Authorization: Key <key>` (`FAL_KEY`).

use std::time::Duration;

use lv_types::{Conversation, LvError, ModelOutput, TransformReport};
use serde_json::{Value, json};

use crate::{
    HttpRequest, ProviderAdapter, StreamParser, Target,
    exec::ForwardBody,
    media::{self, Image, ImageFormat, MediaBody, MediaFlow, MediaKind, MediaStep},
};

const ID: &str = "fal_ai";
const BASE: &str = "https://fal.run";

#[derive(Debug, Default)]
pub struct FalAdapter;

fn generate(body: &ForwardBody, target: &Target) -> Result<MediaFlow, LvError> {
    let ask = media::image_ask(body, ID)?;
    let key = media::api_key(target, ID, "FAL_KEY")?;
    let headers = media::with_extra(vec![("authorization".into(), format!("Key {key}"))], target);
    let model = target.model.strip_prefix("fal_ai/").unwrap_or(&target.model);
    let mut req = json!({"prompt": ask.prompt, "num_images": ask.n});
    if let Some((w, h)) = ask.size {
        req["image_size"] = json!({"width": w, "height": h});
    }
    if let Some(f) = &ask.output_format {
        req["output_format"] = json!(f);
    }
    if let Some(n) = &ask.negative_prompt {
        req["negative_prompt"] = json!(n);
    }
    if let Some(s) = ask.seed {
        req["seed"] = json!(s);
    }
    if ask.format == ImageFormat::B64 {
        req["sync_mode"] = json!(true);
    }
    let step = MediaStep::post(format!("{}/{model}", media::base(target, BASE)), headers, MediaBody::Json(req));
    Ok(MediaFlow::new(step, move |reply| {
        let v = reply.json(ID)?;
        let list = match (v.get("images").and_then(Value::as_array), v.get("image")) {
            (Some(list), _) => list.clone(),
            (None, Some(one)) => vec![one.clone()],
            _ => return Err(media::unreadable(ID)),
        };
        let images: Vec<Image> = list
            .iter()
            .filter_map(|i| i.get("url").and_then(Value::as_str))
            .map(|u| Image::Url(u.to_string()))
            .collect();
        if images.is_empty() {
            return Err(media::unreadable(ID));
        }
        media::deliver_images(ID, images, ask.format)
    }))
}

impl ProviderAdapter for FalAdapter {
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
