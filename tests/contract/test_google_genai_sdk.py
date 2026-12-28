"""Contract tests: the official Google GenAI SDK against the gateway's Gemini-format endpoint,
backed by non-Google providers."""

import os

import pytest
from google import genai
from google.genai import types

BASE_URL = os.environ["LV_BASE_URL"]
KEY = os.environ["LV_KEY"]


@pytest.fixture
def client():
    return genai.Client(api_key=KEY, http_options=types.HttpOptions(base_url=BASE_URL, api_version="v1beta"))


@pytest.mark.parametrize("model", ["gpt", "claude", "gemini"])
def test_generate_content(client, model):
    resp = client.models.generate_content(model=model, contents="hello genai")
    assert resp.text == "Echo: hello genai"
    assert resp.usage_metadata.total_token_count > 0


@pytest.mark.parametrize("model", ["gpt", "claude"])
def test_generate_content_stream(client, model):
    chunks = list(client.models.generate_content_stream(model=model, contents="stream genai"))
    assert "".join(c.text or "" for c in chunks) == "Echo: stream genai"


def test_count_tokens(client):
    assert client.models.count_tokens(model="gpt", contents="count me").total_tokens > 0
