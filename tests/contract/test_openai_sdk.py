"""Contract tests: the official OpenAI Python SDK against a running LLMVega gateway.

Run through scripts/contract-test.sh, which starts the mock provider and the gateway and
exports LV_BASE_URL / LV_KEY.
"""

import json
import os

import openai
import pytest

BASE_URL = os.environ["LV_BASE_URL"]
KEY = os.environ["LV_KEY"]


@pytest.fixture
def client():
    return openai.OpenAI(base_url=f"{BASE_URL}/v1", api_key=KEY, max_retries=0)


@pytest.mark.parametrize("model", ["gpt", "claude", "gemini", "bedrock", "cohere", "ollama"])
def test_chat_completion(client, model):
    resp = client.chat.completions.create(model=model, messages=[{"role": "user", "content": "contract test"}])
    assert resp.choices[0].message.content == "Echo: contract test"
    assert resp.choices[0].finish_reason == "stop"
    assert resp.usage.completion_tokens == 3


@pytest.mark.parametrize("model", ["gpt", "claude", "gemini", "bedrock", "cohere", "ollama"])
def test_streaming_with_usage(client, model):
    stream = client.chat.completions.create(
        model=model,
        messages=[{"role": "user", "content": "stream please"}],
        stream=True,
        stream_options={"include_usage": True},
    )
    text, usage, finish = "", None, None
    for chunk in stream:
        if chunk.usage:
            usage = chunk.usage
        for choice in chunk.choices:
            text += choice.delta.content or ""
            finish = choice.finish_reason or finish
    assert text == "Echo: stream please"
    assert finish == "stop"
    assert usage is not None and usage.completion_tokens == 3


def test_tool_calls(client):
    resp = client.chat.completions.create(
        model="tools",
        messages=[{"role": "user", "content": "weather in Paris?"}],
        tools=[{"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object"}}}],
    )
    call = resp.choices[0].message.tool_calls[0]
    assert call.function.name == "get_weather"
    assert json.loads(call.function.arguments) == {"location": "Paris"}
    assert resp.choices[0].finish_reason == "tool_calls"


def test_streaming_tool_calls(client):
    stream = client.chat.completions.create(
        model="tools",
        stream=True,
        messages=[{"role": "user", "content": "weather?"}],
        tools=[{"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object"}}}],
    )
    name, args = None, ""
    for chunk in stream:
        for choice in chunk.choices:
            for tc in choice.delta.tool_calls or []:
                name = tc.function.name or name
                args += tc.function.arguments or ""
    assert name == "get_weather"
    assert json.loads(args) == {"location": "Paris"}


def test_embeddings(client):
    resp = client.embeddings.create(model="gpt", input=["a", "b"], dimensions=4)
    assert len(resp.data) == 2
    assert len(resp.data[0].embedding) == 4


def test_models_list(client):
    ids = {m.id for m in client.models.list()}
    assert {"gpt", "claude", "tools"} <= ids


def test_errors_raise_matching_sdk_exceptions(client):
    with pytest.raises(openai.NotFoundError):
        client.chat.completions.create(model="does-not-exist", messages=[{"role": "user", "content": "x"}])
    with pytest.raises(openai.RateLimitError):
        client.chat.completions.create(model="limited", messages=[{"role": "user", "content": "x"}])
    with pytest.raises(openai.BadRequestError) as exc:
        client.chat.completions.create(model="tiny-nofallback", messages=[{"role": "user", "content": "x"}])
    assert exc.value.code == "context_window_exceeded"
    bad = openai.OpenAI(base_url=f"{BASE_URL}/v1", api_key="sk-wrong-000000000000", max_retries=0)
    with pytest.raises(openai.AuthenticationError):
        bad.chat.completions.create(model="gpt", messages=[{"role": "user", "content": "x"}])


def test_fallback_is_transparent_to_the_client(client):
    raw = client.chat.completions.with_raw_response.create(
        model="broken", messages=[{"role": "user", "content": "fall back"}]
    )
    assert raw.headers["x-llmvega-fallbacks"] == "claude"
    assert raw.parse().choices[0].message.content == "Echo: fall back"


def test_completions(client):
    resp = client.completions.create(model="gpt", prompt="legacy prompt")
    assert resp.choices[0].text == "Echo: legacy prompt"
    stream = client.completions.create(model="gpt", prompt="a b", stream=True)
    assert "".join(c.choices[0].text for c in stream if c.choices).strip() == "Echo: a b"


def test_images_and_moderations(client):
    img = client.images.generate(model="gpt", prompt="a lighthouse", n=2)
    assert len(img.data) == 2 and img.data[0].b64_json
    mod = client.moderations.create(model="gpt", input=["fine", "graphic violence"])
    assert [r.flagged for r in mod.results] == [False, True]


def test_audio_speech_and_transcription(client, tmp_path):
    speech = client.audio.speech.create(model="gpt", voice="alloy", input="read this")
    assert speech.content == b"MOCKAUDIO:alloy:read this"
    clip = tmp_path / "clip.mp3"
    clip.write_bytes(b"\x00" * 321)
    with clip.open("rb") as f:
        text = client.audio.transcriptions.create(model="gpt", file=f)
    assert text.text == "transcribed clip.mp3 (321 bytes) with mock-gpt"


def test_responses_api(client):
    resp = client.responses.create(model="gpt", input="responses please")
    assert resp.output_text == "Echo: responses please"
    events = [e.type for e in client.responses.create(model="gpt", input="x", stream=True)]
    assert events[0] == "response.created" and events[-1] == "response.completed"


@pytest.mark.parametrize("model", ["vertex-gemini", "vertex-claude", "azure"])
def test_cloud_deployments(client, model):
    resp = client.chat.completions.create(model=model, messages=[{"role": "user", "content": "cloud"}])
    assert resp.choices[0].message.content == "Echo: cloud"


@pytest.mark.parametrize("model", ["claude", "gemini", "bedrock"])
def test_responses_bridged_to_other_providers(client, model):
    resp = client.responses.create(model=model, input="bridged", instructions="be brief")
    assert resp.output_text == "Echo: bridged"
    with client.responses.stream(model=model, input="bridged stream") as stream:
        text = "".join(e.delta for e in stream if e.type == "response.output_text.delta")
        final = stream.get_final_response()
    assert text == "Echo: bridged stream"
    assert final.output_text == "Echo: bridged stream"


def test_replicate_through_gateway(client):
    resp = client.chat.completions.create(model="replicate", messages=[{"role": "user", "content": "hi replicate"}])
    assert resp.choices[0].message.content == "Echo: hi replicate"
