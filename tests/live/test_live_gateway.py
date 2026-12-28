"""Live end-to-end checks: official SDKs → real `llmvega` binary → real provider APIs.
Run through scripts/live-gateway.sh, which configures only the providers present in live.env."""

import decimal
import json
import os
import time
import uuid

import anthropic
import httpx
import openai
import pytest

BASE = os.environ["LV_BASE_URL"]
KEY = os.environ["LV_KEY"]
GROUPS = os.environ["LV_LIVE_GROUPS"].split(",")


@pytest.fixture
def oai():
    return openai.OpenAI(base_url=f"{BASE}/v1", api_key=KEY, max_retries=0)


@pytest.fixture
def ant():
    return anthropic.Anthropic(base_url=BASE, api_key=KEY, max_retries=0)


PROMPT = [{"role": "user", "content": "Reply with exactly the word: pong"}]
TOOLS = [{"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}}}]


@pytest.mark.parametrize("model", GROUPS)
def test_openai_sdk_chat_stream_and_tools(oai, model):
    r = oai.chat.completions.create(model=model, messages=PROMPT, max_tokens=50)
    assert "pong" in r.choices[0].message.content.lower()
    assert r.usage.prompt_tokens > 0
    text = "".join(c.choices[0].delta.content or "" for c in oai.chat.completions.create(model=model, messages=PROMPT, max_tokens=50, stream=True) if c.choices)
    assert "pong" in text.lower()
    r = oai.chat.completions.create(model=model, max_tokens=200, tools=TOOLS, tool_choice="required",
                                    messages=[{"role": "user", "content": "Weather in Paris? Use the tool."}])
    call = r.choices[0].message.tool_calls[0]
    assert call.function.name == "get_weather"
    assert "paris" in json.loads(call.function.arguments)["city"].lower()


@pytest.mark.parametrize("model", GROUPS)
def test_anthropic_sdk_messages(ant, model):
    m = ant.messages.create(model=model, max_tokens=50, messages=PROMPT)
    assert "pong" in m.content[0].text.lower()
    with ant.messages.stream(model=model, max_tokens=50, messages=PROMPT) as s:
        assert "pong" in "".join(s.text_stream).lower()


@pytest.mark.parametrize("model", GROUPS)
def test_responses_api(oai, model):
    r = oai.responses.create(model=model, input="Reply with exactly the word: pong", max_output_tokens=50)
    assert "pong" in r.output_text.lower()


@pytest.mark.skipif("claude" not in GROUPS, reason="needs an Anthropic deployment")
def test_anthropic_count_tokens_native(ant):
    assert ant.messages.count_tokens(model="claude", messages=PROMPT).input_tokens > 0


@pytest.mark.skipif("fallback" not in GROUPS, reason="needs two providers")
def test_real_fallback(oai):
    raw = oai.chat.completions.with_raw_response.create(model="fallback", messages=PROMPT, max_tokens=50)
    assert raw.headers["x-llmvega-fallbacks"]
    assert "pong" in raw.parse().choices[0].message.content.lower()


STORED = bool(os.environ.get("LV_LIVE_STORED"))
CHAT_GROUPS = [g for g in GROUPS if g != "fallback"]


@pytest.mark.skipif(not STORED, reason="needs LV_LIVE_DATABASE_URL")
@pytest.mark.parametrize("model", CHAT_GROUPS)
def test_stored_responses_remember(oai, model):
    first = oai.responses.create(model=model, max_output_tokens=300, input="Remember this code word: marigold. Reply only with OK.")
    assert first.id.startswith("resp_")
    second = oai.responses.create(model=model, max_output_tokens=300, previous_response_id=first.id,
                                  input="What was the code word? Reply with only the word.")
    assert "marigold" in second.output_text.lower(), second.output_text
    assert second.previous_response_id == first.id

    # The official client reads and removes them.
    assert oai.responses.retrieve(second.id).output_text == second.output_text
    items = oai.responses.input_items.list(second.id)
    assert len(items.data) == 1
    oai.responses.delete(first.id)
    with pytest.raises(openai.NotFoundError):
        oai.responses.retrieve(first.id)
    with pytest.raises(openai.BadRequestError):
        oai.responses.create(model=model, max_output_tokens=50, input="Continue.", previous_response_id=second.id)


@pytest.mark.skipif(not STORED, reason="needs LV_LIVE_DATABASE_URL")
@pytest.mark.parametrize("model", CHAT_GROUPS)
def test_stored_responses_stream(oai, model):
    with oai.responses.stream(model=model, max_output_tokens=300, input="Remember this code word: juniper. Reply only with OK.") as stream:
        done = stream.get_final_response()
    assert done.id.startswith("resp_")
    follow = oai.responses.create(model=model, max_output_tokens=300, previous_response_id=done.id,
                                  input="What was the code word? Reply with only the word.")
    assert "juniper" in follow.output_text.lower(), follow.output_text


@pytest.mark.skipif(not STORED or len(CHAT_GROUPS) < 2, reason="needs LV_LIVE_DATABASE_URL and two providers")
def test_stored_responses_move_between_providers(oai):
    a, b = CHAT_GROUPS[0], CHAT_GROUPS[1]
    first = oai.responses.create(model=a, max_output_tokens=300, input="Remember this code word: heron. Reply only with OK.")
    second = oai.responses.create(model=b, max_output_tokens=300, previous_response_id=first.id,
                                  input="What was the code word? Reply with only the word.")
    assert "heron" in second.output_text.lower(), second.output_text
    third = oai.responses.create(model=a, max_output_tokens=300, previous_response_id=second.id,
                                 input="And once more: what was the code word? Reply with only the word.")
    assert "heron" in third.output_text.lower(), third.output_text


@pytest.mark.skipif(not STORED, reason="needs LV_LIVE_DATABASE_URL")
@pytest.mark.parametrize("model", CHAT_GROUPS)
def test_stored_responses_replay_through_the_sdk(oai, model):
    first = oai.responses.create(model=model, max_output_tokens=300, input="Reply with exactly the word: pong")
    events = list(oai.responses.retrieve(first.id, stream=True))
    assert events[0].type == "response.created"
    assert events[-1].type == "response.completed"
    assert events[-1].response.output_text == first.output_text
    deltas = "".join(e.delta for e in events if e.type == "response.output_text.delta")
    assert deltas == first.output_text


@pytest.mark.parametrize("model", CHAT_GROUPS)
def test_compacted_conversations_carry_on(oai, model):
    long = [
        {"role": "user", "content": "The code word for this project is kestrel. Remember it."},
        {"role": "assistant", "content": "Understood: the code word is kestrel."},
        {"role": "user", "content": "We also decided to ship on Tuesday."},
        {"role": "assistant", "content": "Noted: shipping on Tuesday."},
    ]
    compacted = oai.responses.compact(model=model, input=long)
    assert compacted.output
    carried = [item.model_dump(exclude_none=True) for item in compacted.output]
    carried.append({"role": "user", "content": "What was the code word? Reply with only the word."})
    follow = oai.responses.create(model=model, max_output_tokens=300, input=carried, store=False)
    assert "kestrel" in follow.output_text.lower(), follow.output_text


@pytest.mark.parametrize("model", CHAT_GROUPS)
def test_websocket_mode(oai, model):
    with oai.responses.connect() as connection:
        connection.response.create(model=model, max_output_tokens=300, input="Reply with exactly the word: pong")
        text, last = "", None
        for event in connection:
            if event.type == "response.output_text.delta":
                text += event.delta
            if event.type in ("response.completed", "response.failed", "error"):
                last = event
                break
        assert last is not None and last.type == "response.completed", last
        assert "pong" in text.lower()


TEAM_PROVIDERS = {
    "openai": ("LV_LIVE_OPENAI_API_KEY", "LV_LIVE_OPENAI_MODEL"),
    "anthropic": ("LV_LIVE_ANTHROPIC_API_KEY", "LV_LIVE_ANTHROPIC_MODEL"),
}


@pytest.mark.skipif(not STORED, reason="needs LV_LIVE_DATABASE_URL")
@pytest.mark.parametrize("provider", sorted(TEAM_PROVIDERS))
def test_a_team_brings_its_own_real_key(provider):
    secret_env, model_env = TEAM_PROVIDERS[provider]
    if not os.environ.get(secret_env):
        pytest.skip(f"needs {secret_env}")
    admin = httpx.Client(base_url=BASE, headers={"authorization": f"Bearer {KEY}"}, timeout=60)
    suffix = uuid.uuid4().hex[:8]
    team = admin.post("/admin/v1/teams", json={"name": f"byok-{suffix}"}).json()["id"]
    outsider_team = admin.post("/admin/v1/teams", json={"name": f"other-{suffix}"}).json()["id"]
    name = f"our-{provider}-{suffix}"
    made = admin.post(f"/admin/v1/teams/{team}/models", json={
        "name": name, "provider": provider, "model": os.environ[model_env], "api_key": os.environ[secret_env],
    })
    assert made.status_code == 201, made.status_code
    assert os.environ[secret_env] not in made.text
    member = admin.post("/admin/v1/keys", json={"team_id": team}).json()["key"]
    outsider = admin.post("/admin/v1/keys", json={"team_id": outsider_team}).json()["key"]

    client = openai.OpenAI(base_url=f"{BASE}/v1", api_key=member)
    reply = client.chat.completions.create(model=name, max_tokens=50, messages=PROMPT)
    assert "pong" in reply.choices[0].message.content.lower()
    with pytest.raises(openai.NotFoundError):
        openai.OpenAI(base_url=f"{BASE}/v1", api_key=outsider).chat.completions.create(
            model=name, max_tokens=50, messages=PROMPT)

    # A wrong key fails at the provider: nothing falls back on the gateway's own.
    item = f"/admin/v1/teams/{team}/models/{made.json()['id']}"
    assert admin.patch(item, json={"api_key": "not-a-real-key"}).status_code == 200
    with pytest.raises(openai.AuthenticationError):
        client.chat.completions.create(model=name, max_tokens=50, messages=PROMPT)


def _recorded(call_id):
    """The request as logged, once the usage pipeline has delivered it."""
    for _ in range(100):
        r = httpx.get(f"{BASE}/admin/v1/requests/{call_id}", headers={"authorization": f"Bearer {KEY}"}, timeout=10)
        if r.status_code == 200:
            return r.json()
        assert r.status_code == 404, r.text
        time.sleep(0.2)
    raise AssertionError(f"request {call_id} never reached the record")


@pytest.mark.skipif(not STORED, reason="needs a database")
@pytest.mark.parametrize("model", [g for g in GROUPS if g != "fallback"])
def test_real_requests_are_priced_and_recorded(model):
    body = {"model": model, "messages": PROMPT, "max_tokens": 50}
    r = httpx.post(f"{BASE}/v1/chat/completions", json=body, headers={"authorization": f"Bearer {KEY}"}, timeout=60)
    assert r.status_code == 200, r.text
    stated = decimal.Decimal(r.headers["x-llmvega-response-cost"])
    assert stated > 0, "this model has a price in the catalog"
    row = _recorded(r.headers["x-llmvega-call-id"])
    assert decimal.Decimal(row["cost"]) == stated
    assert row["prompt_tokens"] == r.json()["usage"]["prompt_tokens"] > 0
    assert row["completion_tokens"] == r.json()["usage"]["completion_tokens"] > 0
    assert not row["usage_estimated"], "the provider said what it used"

    # A stream reports usage at its end, and that is what is recorded.
    stream = {**body, "stream": True, "stream_options": {"include_usage": True}}
    with httpx.stream("POST", f"{BASE}/v1/chat/completions", json=stream, headers={"authorization": f"Bearer {KEY}"}, timeout=60) as s:
        assert s.status_code == 200
        call_id = s.headers["x-llmvega-call-id"]
        usage = None
        for line in s.iter_lines():
            if line.startswith("data: {"):
                usage = json.loads(line[6:]).get("usage") or usage
    assert usage, "the stream reported its usage"
    row = _recorded(call_id)
    assert row["prompt_tokens"] == usage["prompt_tokens"] > 0
    assert decimal.Decimal(row["cost"]) > 0
    assert not row["usage_estimated"]
