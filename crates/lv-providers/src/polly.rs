//! Amazon Polly speech (`POST /v1/speech`, signed with SigV4 for the `polly` service).
//!
//! The deployment's model is Polly's engine (`standard`, `neural`, `long-form`, `generative`) and a
//! request's `voice` a Polly voice ID (`Joanna`). Input that starts with `<speak>` is sent as SSML.
//! MP3 is given as it is and WAV made from Polly's 16 kHz PCM; Opus, AAC, FLAC and raw PCM (which
//! OpenAI's callers expect at 24 kHz) are refused. Credentials are found as Bedrock's are.

use std::time::{Duration, SystemTime};

use lv_types::{Conversation, ErrorKind, LvError, ModelOutput, TransformReport};
use serde_json::{Value, json};

use crate::{
    HttpRequest, ProviderAdapter, StreamParser, Target,
    exec::ForwardBody,
    media::{self, MediaBody, MediaFlow, MediaKind, MediaStep, Next},
    sigv4,
};

const ID: &str = "aws_polly";

#[derive(Debug, Default)]
pub struct PollyAdapter {
    assume_role: crate::auth::AwsAssumeRole,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn speak(body: &ForwardBody, target: &Target) -> Result<MediaFlow, LvError> {
    let ask = media::speech_ask(body, ID)?;
    let voice = ask
        .voice
        .clone()
        .ok_or_else(|| LvError::bad_request("`voice` is required: a Polly voice ID").with_param("voice"))?;
    let output = match ask.format.as_str() {
        "mp3" => "mp3",
        "wav" => "pcm",
        other => return Err(media::format_refused(ID, other, "mp3 or wav")),
    };
    let region = target.region.clone().or_else(|| env("AWS_REGION")).or_else(|| env("AWS_DEFAULT_REGION"));
    let region = region
        .ok_or_else(|| LvError::bad_request("aws_polly deployments need `region` (or AWS_REGION)").with_provider(ID))?;
    let mut req = json!({"Text": ask.input, "VoiceId": voice, "OutputFormat": output, "Engine": target.model});
    if output == "pcm" {
        req["SampleRate"] = json!("16000");
    }
    if ask.input.trim_start().starts_with("<speak") {
        req["TextType"] = json!("ssml");
    }
    let payload = serde_json::to_vec(&req).map_err(|e| LvError::internal(e.to_string()))?;
    let base = media::base(target, &format!("https://polly.{region}.amazonaws.com"));
    let host = base.split("://").nth(1).unwrap_or(&base).split('/').next().unwrap_or_default().to_string();
    let prefix = base.split("://").nth(1).and_then(|r| r.find('/').map(|at| r[at..].to_string())).unwrap_or_default();
    let creds = crate::auth::static_aws_credentials(target).ok_or_else(|| {
        LvError::new(
            ErrorKind::Authentication,
            "no AWS credentials for aws_polly: set credentials.aws_access_key_id/aws_secret_access_key or the AWS_* environment variables",
        )
        .with_provider(ID)
    })?;
    let path = format!("{prefix}/v1/speech");
    let headers = sigv4::sign_post(&host, &path, &payload, &creds, &region, "polly", SystemTime::now());
    let headers = media::with_extra(headers.into_iter().filter(|(k, _)| k != "content-type").collect(), target);
    let step = MediaStep::post(
        format!("{base}/v1/speech"),
        headers,
        MediaBody::Raw { content_type: "application/json".into(), data: payload.into() },
    );
    let format = ask.format.clone();
    Ok(MediaFlow::new(step, move |reply| {
        let body = if format == "wav" { media::wav(&reply.body, 16000, 1) } else { reply.body };
        Ok(Next::Done(media::audio_answer(&format, body)))
    }))
}

impl ProviderAdapter for PollyAdapter {
    fn id(&self) -> &str {
        ID
    }

    fn credential_source(&self) -> Option<&dyn crate::auth::CredentialSource> {
        Some(&self.assume_role)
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
            _ => Err(media::not_served(ID, path, "`/v1/audio/speech`")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Secret;

    #[test]
    fn signs_for_polly_and_refuses_what_it_cannot_give() {
        let mut t = Target {
            provider: ID.into(),
            model: "neural".into(),
            region: Some("eu-west-1".into()),
            ..Default::default()
        };
        t.credentials.insert("aws_access_key_id".into(), Secret::new("AKID"));
        t.credentials.insert("aws_secret_access_key".into(), Secret::new("secret"));
        let flow =
            speak(&ForwardBody::Json(json!({"input": "hi", "voice": "Joanna", "response_format": "wav"})), &t).unwrap();
        assert_eq!(flow.first.url, "https://polly.eu-west-1.amazonaws.com/v1/speech");
        let auth = flow.first.headers.iter().find(|(k, _)| k == "authorization").unwrap();
        assert!(auth.1.contains("/eu-west-1/polly/aws4_request"));
        let MediaBody::Raw { data, .. } = &flow.first.body else { panic!() };
        let sent: Value = serde_json::from_slice(data).unwrap();
        assert_eq!(sent["OutputFormat"], "pcm");
        assert_eq!(sent["Engine"], "neural");
        let refused =
            speak(&ForwardBody::Json(json!({"input": "hi", "voice": "Joanna", "response_format": "pcm"})), &t);
        assert_eq!(refused.err().unwrap().kind, ErrorKind::UnsupportedParams);
    }
}
