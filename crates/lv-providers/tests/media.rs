//! Image and audio providers end to end against the mock, through `exec::forward` as the gateway
//! calls it: each request in OpenAI's shape, each answer back in OpenAI's shape.

use base64::Engine;
use bytes::Bytes;
use futures::StreamExt;
use lv_mock_provider::MockProvider;
use lv_providers::{
    NativeApi, ProviderRegistry, Secret, Target,
    exec::{self, FormValue, ForwardBody},
};
use lv_types::{ErrorKind, LvError};
use serde_json::{Value, json};

const KEY: &str = "mock-key";

fn target(provider: &str, model: &str, mock: &MockProvider, base: &str) -> Target {
    Target {
        provider: provider.into(),
        model: model.into(),
        api_base: Some(format!("http://{}/media/{base}", mock.addr)),
        api_key: Some(Secret::new(KEY)),
        ..Default::default()
    }
}

fn aws(mut t: Target) -> Target {
    t.api_key = None;
    t.region = Some("us-east-1".into());
    t.credentials.insert("aws_access_key_id".into(), Secret::new("AKIDMOCK"));
    t.credentials.insert("aws_secret_access_key".into(), Secret::new("mock-secret"));
    t
}

async fn call(t: &Target, path: &str, body: ForwardBody) -> Result<(String, Bytes), LvError> {
    let client = lv_http::build_client().unwrap();
    let adapter = ProviderRegistry::builtin().get(&t.provider).unwrap();
    let out = exec::forward(&client, adapter.as_ref(), t, NativeApi::OpenAi, path, &body, &[]).await?;
    let mut bytes = Vec::new();
    let mut stream = out.body;
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk?);
    }
    Ok((out.content_type.unwrap_or_default(), Bytes::from(bytes)))
}

async fn call_json(t: &Target, path: &str, body: ForwardBody) -> Value {
    let (ct, bytes) = call(t, path, body).await.unwrap_or_else(|e| panic!("{} {path}: {e}", t.provider));
    assert_eq!(ct, "application/json", "{}", t.provider);
    serde_json::from_slice(&bytes).unwrap()
}

fn image(body: Value) -> ForwardBody {
    ForwardBody::Json(body)
}

fn audio_form(fields: &[(&str, &str)]) -> ForwardBody {
    let mut f: Vec<(String, FormValue)> =
        fields.iter().map(|(k, v)| ((*k).to_string(), FormValue::Text((*v).to_string()))).collect();
    f.push((
        "file".into(),
        FormValue::File { filename: "talk.mp3".into(), content_type: None, data: Bytes::from_static(b"ID3audio") },
    ));
    ForwardBody::Multipart(f)
}

fn decoded(v: &Value, i: usize) -> String {
    let d = v["data"][i]["b64_json"].as_str().unwrap_or_else(|| panic!("no b64_json in {v}"));
    String::from_utf8(base64::engine::general_purpose::STANDARD.decode(d).unwrap()).unwrap()
}

fn recorded(mock: &MockProvider, path: &str) -> Vec<lv_mock_provider::RecordedRequest> {
    mock.state.requests().into_iter().filter(|r| r.path == path).collect()
}

#[tokio::test]
async fn deepgram_transcribes_and_speaks() {
    let mock = MockProvider::start(KEY).await;
    let t = target("deepgram", "nova-3", &mock, "deepgram");
    let v = call_json(&t, "audio/transcriptions", audio_form(&[])).await;
    assert_eq!(v, json!({"text": "Hello from the mock. Goodbye.", "usage": {"type": "duration", "seconds": 3.25}}));
    let sent = &recorded(&mock, "/media/deepgram/v1/listen")[0].body;
    assert_eq!(
        (sent["query"]["model"].as_str(), sent["query"]["detect_language"].as_str()),
        (Some("nova-3"), Some("true"))
    );
    assert_eq!(sent["content_type"], "audio/mpeg");
    assert_eq!(sent["bytes"], 8);

    let v = call_json(
        &t,
        "audio/transcriptions",
        audio_form(&[
            ("response_format", "verbose_json"),
            ("language", "en"),
            ("timestamp_granularities[]", "word"),
            ("timestamp_granularities[]", "segment"),
        ]),
    )
    .await;
    assert_eq!(v["duration"], 3.25);
    assert_eq!(v["language"], "en");
    assert_eq!(v["words"][3], json!({"word": "mock.", "start": 0.8, "end": 1.2}));
    assert_eq!(v["segments"][1]["text"], "Goodbye.");

    let (ct, body) =
        call(&t, "audio/speech", ForwardBody::Json(json!({"input": "hi", "voice": "aura-2-zeus-en"}))).await.unwrap();
    assert_eq!((ct.as_str(), &body[..]), ("audio/mpeg", &b"deepgram:mp3:hi"[..]));
    assert_eq!(recorded(&mock, "/media/deepgram/v1/speak")[0].body["query"]["model"], "aura-2-zeus-en");
    call(&t, "audio/speech", ForwardBody::Json(json!({"input": "hi", "response_format": "wav"}))).await.unwrap();
    let q = &recorded(&mock, "/media/deepgram/v1/speak")[1].body["query"];
    assert_eq!(
        (q["encoding"].as_str(), q["container"].as_str(), q["model"].as_str()),
        (Some("linear16"), Some("wav"), Some("nova-3"))
    );

    let refused = call(&t, "images/generations", image(json!({"prompt": "x"}))).await.unwrap_err();
    assert_eq!(refused.kind, ErrorKind::UnsupportedParams);
    let mut wrong = t.clone();
    wrong.api_key = Some(Secret::new("nope"));
    let e = call(&wrong, "audio/transcriptions", audio_form(&[])).await.unwrap_err();
    assert_eq!((e.kind, e.message.as_str()), (ErrorKind::Authentication, "Invalid credentials."));
}

#[tokio::test]
async fn elevenlabs_speaks_and_transcribes() {
    let mock = MockProvider::start(KEY).await;
    let t = target("elevenlabs", "eleven_multilingual_v2", &mock, "elevenlabs");
    let (ct, body) =
        call(&t, "audio/speech", ForwardBody::Json(json!({"input": "hi", "voice": "voice-1", "speed": 1.1})))
            .await
            .unwrap();
    assert_eq!((ct.as_str(), &body[..]), ("audio/mpeg", &b"elevenlabs:mp3_44100_128:voice-1"[..]));
    let sent = &recorded(&mock, "/media/elevenlabs/v1/text-to-speech")[0].body;
    assert_eq!(
        sent["body"],
        json!({"text": "hi", "model_id": "eleven_multilingual_v2", "voice_settings": {"speed": 1.1}})
    );
    let (ct, body) =
        call(&t, "audio/speech", ForwardBody::Json(json!({"input": "hi", "voice": "v", "response_format": "wav"})))
            .await
            .unwrap();
    assert_eq!((ct.as_str(), body.len(), &body[..4]), ("audio/wav", 48, &b"RIFF"[..]));
    let e =
        call(&t, "audio/speech", ForwardBody::Json(json!({"input": "hi", "voice": "v", "response_format": "flac"})))
            .await
            .unwrap_err();
    assert_eq!(e.kind, ErrorKind::UnsupportedParams);

    let st = target("elevenlabs", "scribe_v1", &mock, "elevenlabs");
    let v = call_json(
        &st,
        "audio/transcriptions",
        audio_form(&[("response_format", "verbose_json"), ("timestamp_granularities[]", "word")]),
    )
    .await;
    assert_eq!(v["words"].as_array().unwrap().len(), 3, "spacing and sound events are left out: {v}");
    assert_eq!(v["duration"], 2.75);
    let form = &recorded(&mock, "/media/elevenlabs/v1/speech-to-text")[0].body;
    assert_eq!((form["model_id"].as_str(), form["file"]["bytes"].as_u64()), (Some("scribe_v1"), Some(8)));
}

#[tokio::test]
async fn assemblyai_uploads_polls_and_reads_sentences() {
    let mock = MockProvider::start(KEY).await;
    let t = target("assemblyai", "universal", &mock, "assemblyai");
    let v = call_json(&t, "audio/transcriptions", audio_form(&[("language", "en")])).await;
    assert_eq!(v["usage"]["seconds"], 4.0);
    let job = &recorded(&mock, "/media/assemblyai/v2/transcript")[0].body;
    assert_eq!(
        job,
        &json!({"audio_url": "https://cdn.assemblyai.mock/upload/1", "speech_model": "universal", "language_code": "en"})
    );

    let v = call_json(&t, "audio/transcriptions", audio_form(&[("response_format", "verbose_json")])).await;
    assert_eq!(
        v["segments"][0],
        json!({"id": 0, "seek": 0, "start": 0.0, "end": 1.2, "text": "Hello from the mock.",
        "tokens": [], "temperature": 0.0, "avg_logprob": 0.0, "compression_ratio": 0.0, "no_speech_prob": 0.0})
    );
    let (ct, srt) = call(&t, "audio/transcriptions", audio_form(&[("response_format", "srt")])).await.unwrap();
    assert!(ct.starts_with("text/plain"));
    assert!(String::from_utf8_lossy(&srt).contains("00:00:00,000 --> 00:00:02,500"));
}

#[tokio::test]
async fn soniox_transcribes_then_deletes_what_it_left_there() {
    let mock = MockProvider::start(KEY).await;
    let t = target("soniox", "stt-async-v3", &mock, "soniox");
    let (ct, text) =
        call(&t, "audio/transcriptions", audio_form(&[("response_format", "text"), ("language", "de")])).await.unwrap();
    assert_eq!((ct.as_str(), &text[..]), ("text/plain; charset=utf-8", &b"Hello there.\n"[..]));
    let started = &recorded(&mock, "/media/soniox/v1/transcriptions")[0].body;
    assert_eq!(started, &json!({"model": "stt-async-v3", "file_id": "file-1", "language_hints": ["de"]}));
    let deleted: Vec<Value> =
        recorded(&mock, "/media/soniox/delete").into_iter().map(|r| r.body["id"].clone()).collect();
    assert_eq!(deleted, vec![json!("tr-1"), json!("file-1")]);
}

#[tokio::test]
async fn polly_is_signed() {
    let mock = MockProvider::start(KEY).await;
    let t = aws(target("aws_polly", "neural", &mock, "polly"));
    let (ct, body) =
        call(&t, "audio/speech", ForwardBody::Json(json!({"input": "hi", "voice": "Joanna"}))).await.unwrap();
    assert_eq!((ct.as_str(), &body[..]), ("audio/mpeg", &b"polly:Joanna:neural"[..]));
    let (ct, body) = call(
        &t,
        "audio/speech",
        ForwardBody::Json(json!({"input": "hi", "voice": "Joanna", "response_format": "wav"})),
    )
    .await
    .unwrap();
    assert_eq!((ct.as_str(), body.len()), ("audio/wav", 50));
    assert_eq!(u32::from_le_bytes(body[24..28].try_into().unwrap()), 16000);
}

#[tokio::test]
async fn stability_makes_one_image_a_call() {
    let mock = MockProvider::start(KEY).await;
    let t = target("stability", "sd3.5-large", &mock, "stability");
    let v = call_json(&t, "images/generations", image(json!({"prompt": "a lighthouse", "n": 2, "size": "1792x1024"})))
        .await;
    assert_eq!((decoded(&v, 0).as_str(), decoded(&v, 1).as_str()), ("stability-sd3-1", "stability-sd3-2"));
    let form = &recorded(&mock, "/media/stability/sd3")[0].body;
    assert_eq!(
        form,
        &json!({"prompt": "a lighthouse", "aspect_ratio": "16:9", "output_format": "png", "model": "sd3.5-large"})
    );
    let e = call(&t, "images/generations", image(json!({"prompt": "something forbidden"}))).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::ContentPolicyViolation);
}

#[tokio::test]
async fn black_forest_labs_polls_and_fetches_without_the_key() {
    let mock = MockProvider::start(KEY).await;
    let t = target("black_forest_labs", "flux-pro-1.1", &mock, "bfl");
    let v = call_json(&t, "images/generations", image(json!({"prompt": "a fox", "size": "1024x768"}))).await;
    let url = v["data"][0]["url"].as_str().unwrap();
    assert!(url.ends_with("/media/files/bfl-1.png"), "{v}");
    assert_eq!(recorded(&mock, "/media/bfl/flux-pro-1.1")[0].body["width"], 1024);
    let v =
        call_json(&t, "images/generations", image(json!({"prompt": "a fox", "n": 2, "response_format": "b64_json"})))
            .await;
    assert_eq!(decoded(&v, 0), "PNG:bfl-2.png");
    assert_eq!(decoded(&v, 1), "PNG:bfl-3.png");
    let e = call(&t, "images/generations", image(json!({"prompt": "forbidden fox"}))).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::ContentPolicyViolation);
}

#[tokio::test]
async fn fal_answers_by_address_or_as_data() {
    let mock = MockProvider::start(KEY).await;
    let t = target("fal_ai", "fal-ai/flux/dev", &mock, "fal");
    let v = call_json(&t, "images/generations", image(json!({"prompt": "p", "n": 2, "size": "512x512"}))).await;
    assert!(v["data"][1]["url"].as_str().unwrap().ends_with("/media/files/fal-1.png"));
    let sent = &recorded(&mock, "/media/fal/fal-ai/flux/dev")[0].body;
    assert_eq!(sent, &json!({"prompt": "p", "num_images": 2, "image_size": {"width": 512, "height": 512}}));
    let v = call_json(&t, "images/generations", image(json!({"prompt": "p", "response_format": "b64_json"}))).await;
    assert_eq!(decoded(&v, 0), "fal-0");
    assert!(recorded(&mock, "/media/files").is_empty(), "data needs no fetch");
}

#[tokio::test]
async fn runway_tasks_are_followed() {
    let mock = MockProvider::start(KEY).await;
    let t = target("runwayml", "gen4_image", &mock, "runway");
    let v = call_json(
        &t,
        "images/generations",
        image(json!({"prompt": "p", "size": "1920x1080", "response_format": "b64_json"})),
    )
    .await;
    assert_eq!(decoded(&v, 0), "PNG:task-1.png");
    let sent = &recorded(&mock, "/media/runway/text_to_image")[0];
    assert_eq!(sent.body, json!({"model": "gen4_image", "promptText": "p", "ratio": "1920:1080"}));
    assert_eq!(sent.headers["x-runway-version"], "2024-11-06");
}

#[tokio::test]
async fn gemini_imagen_images_and_speech() {
    let mock = MockProvider::start(KEY).await;
    let imagen = target("gemini", "imagen-4.0-generate-001", &mock, "gemini");
    let v = call_json(&imagen, "images/generations", image(json!({"prompt": "p", "n": 2}))).await;
    assert_eq!((decoded(&v, 0).as_str(), decoded(&v, 1).as_str()), ("imagen-0", "imagen-1"));

    let flash = target("gemini", "gemini-2.5-flash-image", &mock, "gemini");
    let v = call_json(&flash, "images/generations", image(json!({"prompt": "p", "n": 2, "size": "1024x1536"}))).await;
    assert_eq!(v["data"].as_array().unwrap().len(), 2);
    assert_ne!(decoded(&v, 0), decoded(&v, 1));
    let sent = &recorded(&mock, "/media/gemini/generateContent")[0].body["body"];
    assert_eq!(sent["generationConfig"]["imageConfig"]["aspectRatio"], "2:3");
    let e = call(&flash, "images/generations", image(json!({"prompt": "forbidden"}))).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::ContentPolicyViolation);

    let tts = target("gemini", "gemini-2.5-flash-preview-tts", &mock, "gemini");
    let (ct, body) =
        call(&tts, "audio/speech", ForwardBody::Json(json!({"input": "hi", "voice": "Puck"}))).await.unwrap();
    assert_eq!(ct, "audio/wav");
    assert_eq!(&body[44..], b"pcm-Puck");
    let (ct, body) =
        call(&tts, "audio/speech", ForwardBody::Json(json!({"input": "hi", "response_format": "pcm"}))).await.unwrap();
    assert_eq!((ct.as_str(), &body[..]), ("audio/pcm", &b"pcm-Kore"[..]));

    let chat = target("gemini", "gemini-2.5-pro", &mock, "gemini");
    let e = call(&chat, "images/generations", image(json!({"prompt": "p"}))).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::UnsupportedParams);
}

#[tokio::test]
async fn vertex_imagen_with_a_token() {
    let mock = MockProvider::start(KEY).await;
    let mut t = target("vertex_ai", "imagen-3.0-generate-002", &mock, "vertex");
    t.api_key = None;
    t.credentials.insert("access_token".into(), Secret::new(KEY));
    t.credentials.insert("vertex_project".into(), Secret::new("proj"));
    let v = call_json(&t, "images/generations", image(json!({"prompt": "p", "size": "1024x1792"}))).await;
    assert_eq!(decoded(&v, 0), "imagen-0");
    let sent = &recorded(&mock, "/media/vertex/predict")[0].body["body"];
    assert_eq!(sent["parameters"], json!({"sampleCount": 1, "aspectRatio": "9:16"}));
}

#[tokio::test]
async fn bedrock_images_are_signed() {
    let mock = MockProvider::start(KEY).await;
    let canvas = aws(target("bedrock", "amazon.nova-canvas-v1:0", &mock, "bedrock"));
    let v = call_json(&canvas, "images/generations", image(json!({"prompt": "p", "n": 3}))).await;
    assert_eq!(v["data"].as_array().unwrap().len(), 3);
    let sent = &recorded(&mock, "/media/bedrock/invoke")[0].body;
    assert_eq!(sent["model_name"], "amazon.nova-canvas-v1:0");
    assert_eq!(sent["body"]["imageGenerationConfig"]["numberOfImages"], 3);

    let sd = aws(target("bedrock", "stability.sd3-5-large-v1:0", &mock, "bedrock"));
    let v = call_json(&sd, "images/generations", image(json!({"prompt": "p", "n": 2}))).await;
    assert_eq!(v["data"].as_array().unwrap().len(), 2);
    assert_eq!(recorded(&mock, "/media/bedrock/invoke").len(), 3);
    let e = call(&sd, "images/generations", image(json!({"prompt": "forbidden"}))).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::ContentPolicyViolation);
}

#[tokio::test]
async fn recraft_is_forwarded_as_openai() {
    let mock = MockProvider::start(KEY).await;
    let t = Target {
        provider: "recraft".into(),
        model: "recraftv3".into(),
        api_base: Some(mock.openai_base()),
        api_key: Some(Secret::new(KEY)),
        ..Default::default()
    };
    let v = call_json(&t, "images/generations", image(json!({"prompt": "p"}))).await;
    assert!(v["data"].as_array().is_some_and(|d| !d.is_empty()), "{v}");
}
