//! Black Forest Labs (FLUX) images: a job is started at `/v1/{model}` and its `polling_url` read
//! until the image is ready; the image is given by its (short-lived) address, or fetched when
//! `b64_json` is asked for.
//!
//! The deployment's model is BFL's endpoint name (`flux-pro-1.1`, `flux-pro-1.1-ultra`,
//! `flux-dev`, `flux-kontext-pro`). A size is sent as width and height rounded to multiples of 32,
//! or for the ultra models as the nearest aspect ratio. Each image is one job. The key goes as
//! `x-key` (`BFL_API_KEY`).

use std::time::Duration;

use lv_types::{Conversation, LvError, ModelOutput, TransformReport};
use serde_json::{Value, json};

use crate::{
    HttpRequest, ProviderAdapter, StreamParser, Target,
    exec::ForwardBody,
    media::{self, Image, ImageAsk, MediaBody, MediaFlow, MediaKind, MediaStep, Next, poll, send},
};

const ID: &str = "black_forest_labs";
const BASE: &str = "https://api.bfl.ai";
const RATIOS: &[&str] = &["21:9", "16:9", "3:2", "4:3", "1:1", "3:4", "2:3", "9:16", "9:21"];

#[derive(Debug, Default)]
pub struct BflAdapter;

fn job(ask: &ImageAsk, model: &str) -> Value {
    let mut req =
        json!({"prompt": ask.prompt, "output_format": ask.output_format.clone().unwrap_or_else(|| "png".into())});
    if let Some((w, h)) = ask.size {
        if model.contains("ultra") || model.contains("kontext") {
            req["aspect_ratio"] = json!(media::nearest_ratio(w, h, RATIOS));
        } else {
            let round = |x: u32| ((x + 16) / 32 * 32).clamp(256, 1440);
            req["width"] = json!(round(w));
            req["height"] = json!(round(h));
        }
    }
    if let Some(s) = ask.seed {
        req["seed"] = json!(s);
    }
    req
}

struct Run {
    start: MediaStep,
    headers: Vec<(String, String)>,
    ask: ImageAsk,
    images: Vec<Image>,
}

fn generate(body: &ForwardBody, target: &Target) -> Result<MediaFlow, LvError> {
    let ask = media::image_ask(body, ID)?;
    let key = media::api_key(target, ID, "BFL_API_KEY")?;
    let headers = media::with_extra(vec![("x-key".into(), key)], target);
    let model = target.model.strip_prefix("black_forest_labs/").unwrap_or(&target.model);
    let start = MediaStep::post(
        format!("{}/v1/{model}", media::base(target, BASE)),
        headers.clone(),
        MediaBody::Json(job(&ask, model)),
    );
    let run = Run { start: start.clone(), headers, ask, images: Vec::new() };
    Ok(MediaFlow::new(start, move |reply| started(reply, run)))
}

fn started(reply: media::Reply, run: Run) -> Result<Next, LvError> {
    let v = reply.json(ID)?;
    let url = v.get("polling_url").and_then(Value::as_str).map(String::from);
    let url = url.ok_or_else(|| media::unreadable(ID))?;
    Ok(wait(url, run))
}

fn wait(url: String, mut run: Run) -> Next {
    poll(MediaStep::get(url.clone(), run.headers.clone()), move |reply| {
        let v = reply.json(ID)?;
        match v.get("status").and_then(Value::as_str) {
            Some("Ready") => {}
            Some("Pending") | Some("Queued") | Some("Processing") | None => return Ok(wait(url, run)),
            Some(other) => return Err(media::job_failed(ID, format!("the image was not made: {other}"))),
        }
        let sample = v.pointer("/result/sample").and_then(Value::as_str).ok_or_else(|| media::unreadable(ID))?;
        run.images.push(Image::Url(sample.to_string()));
        if run.images.len() as u32 >= run.ask.n {
            return media::deliver_images(ID, run.images, run.ask.format);
        }
        let start = run.start.clone();
        Ok(send(start, move |reply| started(reply, run)))
    })
}

impl ProviderAdapter for BflAdapter {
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
    fn sizes_by_model() {
        let ask = media::image_ask(&ForwardBody::Json(json!({"prompt": "p", "size": "1000x700"})), ID).unwrap();
        let j = job(&ask, "flux-pro-1.1");
        assert_eq!((j["width"].as_u64(), j["height"].as_u64()), (Some(992), Some(704)));
        assert_eq!(job(&ask, "flux-pro-1.1-ultra")["aspect_ratio"], "3:2");
    }
}
