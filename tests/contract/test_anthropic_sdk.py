"""Contract tests: the official Anthropic Python SDK against the gateway's /v1/messages endpoint,
backed by Anthropic and non-Anthropic deployments."""

import os

import anthropic
import pytest

BASE_URL = os.environ["LV_BASE_URL"]
KEY = os.environ["LV_KEY"]


@pytest.fixture
def client():
    return anthropic.Anthropic(base_url=BASE_URL, api_key=KEY, max_retries=0)


@pytest.mark.parametrize("model", ["claude", "gpt", "gemini", "bedrock"])
def test_messages(client, model):
    msg = client.messages.create(model=model, max_tokens=64, messages=[{"role": "user", "content": "anthropic sdk"}])
    assert msg.content[0].type == "text"
    assert msg.content[0].text == "Echo: anthropic sdk"
    assert msg.stop_reason == "end_turn"
    assert msg.usage.output_tokens == 3


@pytest.mark.parametrize("model", ["claude", "gpt", "gemini", "bedrock"])
def test_messages_streaming(client, model):
    with client.messages.stream(
        model=model, max_tokens=64, messages=[{"role": "user", "content": "stream it"}]
    ) as stream:
        text = "".join(stream.text_stream)
        final = stream.get_final_message()
    assert text == "Echo: stream it"
    assert final.stop_reason == "end_turn"
    assert final.usage.output_tokens == 3


@pytest.mark.parametrize("model", ["claude", "tools"])
def test_tool_use(client, model):
    msg = client.messages.create(
        model=model,
        max_tokens=64,
        messages=[{"role": "user", "content": "weather?"}],
        tools=[{"name": "get_weather", "input_schema": {"type": "object"}}],
        tool_choice={"type": "tool", "name": "get_weather"},
    )
    tool = next(b for b in msg.content if b.type == "tool_use")
    assert tool.name == "get_weather"
    assert tool.input == {"location": "Paris"}


def test_errors_map_to_sdk_exceptions(client):
    with pytest.raises(anthropic.NotFoundError):
        client.messages.create(model="nope", max_tokens=8, messages=[{"role": "user", "content": "x"}])
    with pytest.raises(anthropic.RateLimitError):
        client.messages.create(model="limited", max_tokens=8, messages=[{"role": "user", "content": "x"}])
    bad = anthropic.Anthropic(base_url=BASE_URL, api_key="sk-wrong-00000000000000", max_retries=0)
    with pytest.raises(anthropic.AuthenticationError):
        bad.messages.create(model="claude", max_tokens=8, messages=[{"role": "user", "content": "x"}])


def test_count_tokens(client):
    native = client.messages.count_tokens(model="claude", messages=[{"role": "user", "content": "four words right here"}])
    assert native.input_tokens == 1004
    estimated = client.messages.count_tokens(model="gpt", messages=[{"role": "user", "content": "four words right here"}])
    assert estimated.input_tokens > 0
