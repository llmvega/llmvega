//! Bedrock images through `InvokeModel` (`/model/{id}/invoke`): Amazon Titan Image Generator and
//! Nova Canvas (`TEXT_IMAGE`, up to 5 images a call), and Stability's models on Bedrock (one image
//! a call, so `n` above 1 makes `n` calls). Requests are signed as Bedrock's other calls are.
//!
//! Titan and Nova Canvas take a width and height, rounded here to multiples of 16 within their
//! limits (1024 by 1024 when none is asked for), and `quality` `hd` or `high` as `premium`.
//! Stability's take the nearest aspect ratio they offer.

use lv_types::LvError;
use serde_json::{Value, json};

use crate::{
    ProviderAdapter, Target,
    exec::ForwardBody,
    media::{self, Image, ImageAsk, MediaBody, MediaFlow, MediaStep, Next, send},
};

const ID: &str = "bedrock";
const STABILITY_RATIOS: &[&str] = &["16:9", "1:1", "21:9", "2:3", "3:2", "4:5", "5:4", "9:16", "9:21"];
const MOST_AMAZON: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Amazon,
    Stability,
}

fn family(model: &str) -> Option<Family> {
    let m = model.to_ascii_lowercase();
    if m.contains("titan-image") || m.contains("nova-canvas") {
        Some(Family::Amazon)
    } else if m.contains("stability.") {
        Some(Family::Stability)
    } else {
        None
    }
}

fn amazon_body(ask: &ImageAsk) -> Result<Value, LvError> {
    if ask.n > MOST_AMAZON {
        return Err(
            LvError::bad_request(format!("this model makes at most {MOST_AMAZON} images a request")).with_param("n")
        );
    }
    let (w, h) = ask.size.unwrap_or((1024, 1024));
    let round = |x: u32| (x.div_ceil(16) * 16).clamp(320, 4096);
    let mut config = json!({"numberOfImages": ask.n, "width": round(w), "height": round(h)});
    config["quality"] =
        json!(if matches!(ask.quality.as_deref(), Some("hd" | "high")) { "premium" } else { "standard" });
    if let Some(s) = ask.seed {
        config["seed"] = json!(s);
    }
    let mut params = json!({"text": ask.prompt});
    if let Some(n) = &ask.negative_prompt {
        params["negativeText"] = json!(n);
    }
    Ok(json!({"taskType": "TEXT_IMAGE", "textToImageParams": params, "imageGenerationConfig": config}))
}

fn stability_body(ask: &ImageAsk) -> Value {
    let mut b = json!({"prompt": ask.prompt, "mode": "text-to-image", "output_format": ask.output_format.clone().unwrap_or_else(|| "png".into())});
    if let Some((w, h)) = ask.size {
        b["aspect_ratio"] = json!(media::nearest_ratio(w, h, STABILITY_RATIOS));
    }
    if let Some(n) = &ask.negative_prompt {
        b["negative_prompt"] = json!(n);
    }
    if let Some(s) = ask.seed {
        b["seed"] = json!(s);
    }
    b
}

pub(crate) fn flow(adapter: &dyn ProviderAdapter, body: &ForwardBody, target: &Target) -> Result<MediaFlow, LvError> {
    let fam = family(&target.model).ok_or_else(|| {
        media::unsupported(
            ID,
            format!(
                "`{}` is not a Bedrock image model this gateway knows (Titan Image, Nova Canvas, Stability)",
                target.model
            ),
        )
    })?;
    let ask = media::image_ask(body, ID)?;
    let req = match fam {
        Family::Amazon => amazon_body(&ask)?,
        Family::Stability => stability_body(&ask),
    };
    let payload = serde_json::to_vec(&req).map_err(|e| LvError::internal(e.to_string()))?;
    let path = format!("/model/{}/invoke", crate::sigv4::uri_encode(&target.model, false));
    let (url, headers) = adapter.pass_through(target, "POST", &path, &payload)?;
    let step =
        MediaStep::post(url, headers, MediaBody::Raw { content_type: "application/json".into(), data: payload.into() });
    Ok(MediaFlow::new(step.clone(), move |reply| collect(reply, fam, step, ask, Vec::new())))
}

fn collect(
    reply: media::Reply,
    fam: Family,
    step: MediaStep,
    ask: ImageAsk,
    mut images: Vec<Image>,
) -> Result<Next, LvError> {
    let v = reply.json(ID)?;
    if let Some(e) = v.get("error").and_then(Value::as_str).filter(|e| !e.is_empty()) {
        return Err(media::job_failed(ID, e.to_string()));
    }
    if let Some(r) = v.pointer("/finish_reasons/0").and_then(Value::as_str) {
        return Err(media::job_failed(ID, format!("the image was withheld by content moderation ({r})")));
    }
    let found: Vec<Image> = v
        .get("images")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|d| Image::B64(d.to_string()))
        .collect();
    if found.is_empty() {
        return Err(media::unreadable(ID));
    }
    images.extend(found);
    if fam == Family::Amazon || images.len() as u32 >= ask.n {
        return media::deliver_images(ID, images, ask.format);
    }
    Ok(send(step.clone(), move |reply| collect(reply, fam, step, ask, images)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_by_family() {
        let ask = media::image_ask(
            &ForwardBody::Json(json!({"prompt": "p", "n": 2, "size": "1000x1000", "quality": "hd"})),
            ID,
        )
        .unwrap();
        let a = amazon_body(&ask).unwrap();
        assert_eq!(
            a["imageGenerationConfig"],
            json!({"numberOfImages": 2, "width": 1008, "height": 1008, "quality": "premium"})
        );
        assert_eq!(family("us.amazon.nova-canvas-v1:0"), Some(Family::Amazon));
        assert_eq!(family("stability.sd3-5-large-v1:0"), Some(Family::Stability));
        assert_eq!(family("amazon.nova-pro-v1:0"), None);
        assert_eq!(stability_body(&ask)["aspect_ratio"], "1:1");
    }
}
