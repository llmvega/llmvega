//! Runway images: a task is started at `/v1/text_to_image` and read at `/v1/tasks/{id}` until it
//! succeeds; images are given by their (short-lived) addresses, or fetched when `b64_json` is
//! asked for.
//!
//! The deployment's model is Runway's (`gen4_image`, `gen4_image_turbo`). A size becomes the
//! nearest of Runway's resolutions by aspect ratio (1:1 when none is asked for). Each image is one
//! task. The key goes as a bearer token (`RUNWAYML_API_SECRET`), with the API version Runway
//! requires (`X-Runway-Version`, the deployment's `api_version` or 2024-11-06).

use std::time::Duration;

use lv_types::{Conversation, LvError, ModelOutput, TransformReport};
use serde_json::{Value, json};

use crate::{
    HttpRequest, ProviderAdapter, StreamParser, Target,
    exec::ForwardBody,
    media::{self, Image, ImageAsk, MediaBody, MediaFlow, MediaKind, MediaStep, Next, poll, send},
};

const ID: &str = "runwayml";
const BASE: &str = "https://api.dev.runwayml.com";
const VERSION: &str = "2024-11-06";
const RATIOS: &[&str] = &[
    "1920:1080",
    "1080:1920",
    "1024:1024",
    "1360:768",
    "1080:1080",
    "1168:880",
    "1440:1080",
    "1080:1440",
    "1808:768",
    "2112:912",
    "1280:720",
    "720:1280",
    "720:720",
    "960:720",
    "720:960",
    "1680:720",
];

#[derive(Debug, Default)]
pub struct RunwayAdapter;

struct Run {
    base: String,
    start: MediaStep,
    headers: Vec<(String, String)>,
    ask: ImageAsk,
    images: Vec<Image>,
}

fn generate(body: &ForwardBody, target: &Target) -> Result<MediaFlow, LvError> {
    let ask = media::image_ask(body, ID)?;
    let key = media::api_key(target, ID, "RUNWAYML_API_SECRET")?;
    let version = target.api_version.clone().unwrap_or_else(|| VERSION.into());
    let headers = media::with_extra(
        vec![("authorization".into(), format!("Bearer {key}")), ("x-runway-version".into(), version)],
        target,
    );
    let ratio = match ask.size {
        Some((w, h)) if RATIOS.contains(&format!("{w}:{h}").as_str()) => format!("{w}:{h}"),
        Some((w, h)) => media::nearest_ratio(w, h, RATIOS).to_string(),
        None => "1024:1024".into(),
    };
    let mut req = json!({"model": target.model, "promptText": ask.prompt, "ratio": ratio});
    if let Some(s) = ask.seed {
        req["seed"] = json!(s);
    }
    let base = media::base(target, BASE);
    let start = MediaStep::post(format!("{base}/v1/text_to_image"), headers.clone(), MediaBody::Json(req));
    let run = Run { base, start: start.clone(), headers, ask, images: Vec::new() };
    Ok(MediaFlow::new(start, move |reply| started(reply, run)))
}

fn started(reply: media::Reply, run: Run) -> Result<Next, LvError> {
    let id = reply.json(ID)?.get("id").and_then(Value::as_str).map(String::from);
    let id = id.ok_or_else(|| media::unreadable(ID))?;
    Ok(wait(format!("{}/v1/tasks/{id}", run.base), run))
}

fn wait(url: String, mut run: Run) -> Next {
    poll(MediaStep::get(url.clone(), run.headers.clone()), move |reply| {
        let v = reply.json(ID)?;
        match v.get("status").and_then(Value::as_str) {
            Some("SUCCEEDED") => {}
            Some("FAILED") | Some("CANCELLED") => {
                let why = v.get("failure").and_then(Value::as_str).unwrap_or("the task failed");
                return Err(media::job_failed(ID, why.to_string()));
            }
            _ => return Ok(wait(url, run)),
        }
        let outputs = v.get("output").and_then(Value::as_array).ok_or_else(|| media::unreadable(ID))?;
        run.images.extend(outputs.iter().filter_map(Value::as_str).map(|u| Image::Url(u.to_string())));
        if run.images.len() as u32 >= run.ask.n {
            run.images.truncate(run.ask.n as usize);
            return media::deliver_images(ID, run.images, run.ask.format);
        }
        let start = run.start.clone();
        Ok(send(start, move |reply| started(reply, run)))
    })
}

impl ProviderAdapter for RunwayAdapter {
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
