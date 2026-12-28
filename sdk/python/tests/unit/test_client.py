"""The client's own behaviour, against a fake transport: errors mapped to their classes,
retries and when they stop, streams, and putting chunks back together."""

import json

import httpx
import pytest

import llmvega
from llmvega.types import ChatCompletionChunk


def client_with(handler, **kw):
    kw.setdefault("max_retries", 2)
    return llmvega.Client(api_key="sk-test", base_url="http://gw", http_client=httpx.Client(transport=httpx.MockTransport(handler)), **kw)


def error(status, code, message="no", headers=None):
    body = {"error": {"message": message, "type": "x", "code": code, "param": "model", "provider": "openai"}}
    return httpx.Response(status, json=body, headers={"x-llmvega-call-id": "call-1", **(headers or {})})


@pytest.fixture(autouse=True)
def no_sleep(monkeypatch):
    slept = []
    monkeypatch.setattr("llmvega._base.time.sleep", slept.append)
    return slept


@pytest.mark.parametrize(
    "status,code,cls",
    [
        (400, "context_window_exceeded", llmvega.ContextWindowExceededError),
        (400, "content_policy_violation", llmvega.ContentPolicyViolationError),
        (400, "unsupported_params", llmvega.UnsupportedParamsError),
        (401, "authentication_failed", llmvega.AuthenticationError),
        (403, "permission_denied", llmvega.PermissionDeniedError),
        (404, "not_found", llmvega.NotFoundError),
        (429, "budget_exceeded", llmvega.BudgetExceededError),
        (402, "budget_exceeded", llmvega.BudgetExceededError),
        (503, "no_deployments_available", llmvega.NoDeploymentsAvailableError),
        (502, "api_connection_error", llmvega.BadGatewayError),
        (418, "something_new", llmvega.APIStatusError),
    ],
)
def test_errors_are_raised_as_their_kind_with_what_the_gateway_said(status, code, cls):
    c = client_with(lambda req: error(status, code, "it went wrong"), max_retries=0)
    with pytest.raises(cls) as caught:
        c.chat.completions.create(model="m", messages=[])
    e = caught.value
    assert (e.status_code, e.code, e.message, e.param, e.provider, e.call_id) == (
        status, code, "it went wrong", "model", "openai", "call-1")
    assert isinstance(e, llmvega.LLMVegaError)


def test_a_management_problem_document_is_read_too():
    problem = {"type": "https://llmvega.com/problems/invalid_request", "title": "Unprocessable Entity",
               "status": 422, "code": "invalid_request", "detail": "`name` is required"}
    c = client_with(lambda req: httpx.Response(422, json=problem), max_retries=0)
    with pytest.raises(llmvega.UnprocessableEntityError) as caught:
        c.admin.keys.create(name="")
    assert caught.value.message == "`name` is required"
    c = client_with(lambda req: httpx.Response(412, json={**problem, "status": 412, "code": "precondition_failed",
                                                             "detail": "changed"}), max_retries=0)
    with pytest.raises(llmvega.PreconditionFailedError):
        c.admin.keys.update("k1", if_match='"1"', name="x")


def test_a_timeout_the_gateway_reports_is_a_timeout_and_a_status_error():
    c = client_with(lambda req: error(408, "timeout"), max_retries=0)
    with pytest.raises(llmvega.APITimeoutError) as caught:
        c.embeddings.create(model="m", input="x")
    assert isinstance(caught.value, llmvega.APIStatusError)


def test_retries_wait_as_asked_and_stop_at_the_limit(no_sleep):
    calls = []

    def handler(req):
        calls.append(req)
        if len(calls) < 3:
            return error(503, "service_unavailable", headers={"retry-after": "2"})
        return httpx.Response(200, json={"object": "list", "data": []})

    assert client_with(handler).embeddings.create(model="m", input="x").data == []
    assert len(calls) == 3 and no_sleep == [2.0, 2.0]

    calls.clear()
    with pytest.raises(llmvega.RateLimitError):
        client_with(lambda req: calls.append(req) or error(429, "rate_limited")).embeddings.create(model="m", input="x")
    assert len(calls) == 3


def test_a_spent_budget_and_a_bad_request_are_not_retried():
    for status, code in [(429, "budget_exceeded"), (400, "bad_request")]:
        calls = []
        with pytest.raises(llmvega.APIStatusError):
            client_with(lambda req: calls.append(req) or error(status, code)).embeddings.create(model="m", input="x")
        assert len(calls) == 1


def test_an_unreachable_gateway_is_a_connection_error_after_retries():
    calls = []

    def handler(req):
        calls.append(req)
        raise httpx.ConnectError("refused", request=req)

    with pytest.raises(llmvega.APIConnectionError) as caught:
        client_with(handler, max_retries=1).models.list()
    assert "cannot reach the gateway" in str(caught.value)
    assert len(calls) == 2


def test_requests_carry_the_key_routing_hints_and_extra_fields():
    seen = {}

    def handler(req):
        seen["headers"] = req.headers
        seen["body"] = json.loads(req.content)
        return httpx.Response(200, json={"id": "c1", "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}}]},
                              headers={"x-llmvega-model-group": "gpt", "x-llmvega-response-cost": "0.0125",
                                       "x-llmvega-attempts": "2", "x-llmvega-fallbacks": "a,b"})

    reply = client_with(handler).chat.completions.create(
        model="gpt", messages=[{"role": "user", "content": "hi"}], temperature=0.2, tags=["team-a", "eval"],
        priority=1, extra_body={"metadata": {"run": 7}}, user=None)
    assert seen["headers"]["authorization"] == "Bearer sk-test"
    assert seen["headers"]["x-llmvega-tags"] == "team-a,eval"
    assert seen["headers"]["x-llmvega-priority"] == "1"
    assert seen["body"] == {"model": "gpt", "messages": [{"role": "user", "content": "hi"}], "temperature": 0.2,
                            "metadata": {"run": 7}}
    assert reply.text == "ok"
    meta = reply.response_meta
    assert (meta.model_group, meta.cost, meta.attempts, meta.fallbacks) == ("gpt", 0.0125, 2, ["a", "b"])


def sse(*events):
    return "".join(f"data: {json.dumps(e)}\n\n" for e in events) + "data: [DONE]\n\n"


CHUNKS = [
    {"id": "c", "model": "m", "created": 1, "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Hel"}}]},
    {"id": "c", "model": "m", "created": 1, "choices": [{"index": 0, "delta": {"content": "lo"}}]},
    {"id": "c", "model": "m", "created": 1, "choices": [{"index": 0, "delta": {"tool_calls": [
        {"index": 0, "id": "t1", "function": {"name": "get_", "arguments": "{\"a\""}}]}}]},
    {"id": "c", "model": "m", "created": 1, "choices": [{"index": 0, "delta": {"tool_calls": [
        {"index": 0, "function": {"name": "weather", "arguments": ": 1}"}}]}, "finish_reason": "tool_calls"}]},
    {"id": "c", "model": "m", "created": 1, "choices": [], "usage": {"prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7}},
]


def test_a_stream_is_read_chunk_by_chunk_and_put_back_together():
    c = client_with(lambda req: httpx.Response(200, text=": keep-alive\n\n" + sse(*CHUNKS),
                                               headers={"content-type": "text/event-stream", "x-llmvega-model-group": "gpt"}))
    with c.chat.completions.create(model="m", messages=[], stream=True) as stream:
        assert stream.response_meta.model_group == "gpt"
        chunks = list(stream)
    assert all(isinstance(ch, ChatCompletionChunk) for ch in chunks) and len(chunks) == 5
    whole = llmvega.stream_chunk_builder(chunks)
    assert whole.text == "Hello"
    call = whole.choices[0].message.tool_calls[0]
    assert (call.id, call.function.name, call.function.arguments) == ("t1", "get_weather", '{"a": 1}')
    assert whole.choices[0].finish_reason == "tool_calls"
    assert whole.usage.total_tokens == 7
    with pytest.raises(ValueError):
        llmvega.stream_chunk_builder([])


def test_an_error_inside_a_stream_is_raised():
    body = sse(CHUNKS[0]).replace("data: [DONE]\n\n", "") + 'data: {"error": {"message": "provider went away"}}\n\n'
    c = client_with(lambda req: httpx.Response(200, text=body, headers={"content-type": "text/event-stream"}))
    with pytest.raises(llmvega.APIError, match="provider went away"):
        list(c.chat.completions.create(model="m", messages=[], stream=True))


async def test_the_async_client_does_the_same():
    calls = []

    def handler(req):
        calls.append(req)
        if req.url.path == "/v1/embeddings" and len(calls) == 1:
            return error(500, "internal_server_error")
        if req.url.path == "/v1/chat/completions":
            return httpx.Response(200, text=sse(*CHUNKS), headers={"content-type": "text/event-stream"})
        return httpx.Response(200, json={"data": [{"index": 0, "embedding": [0.5]}]})

    import llmvega._base as base

    async def no_wait(_):
        return None

    base.asyncio.sleep, real = no_wait, base.asyncio.sleep
    try:
        async with llmvega.AsyncClient(api_key="k", base_url="http://gw",
                                        http_client=httpx.AsyncClient(transport=httpx.MockTransport(handler))) as c:
            emb = await c.embeddings.create(model="m", input="x")
            assert emb.data[0].embedding == [0.5] and len(calls) == 2
            stream = await c.chat.completions.create(model="m", messages=[], stream=True)
            chunks = [ch async for ch in stream]
            assert llmvega.stream_chunk_builder(chunks).text == "Hello"
    finally:
        base.asyncio.sleep = real


def test_files_go_as_forms_from_paths_bytes_or_tuples(tmp_path):
    seen = []

    def handler(req):
        seen.append(req.content)
        return httpx.Response(200, json={"id": "file-1", "filename": "x", "bytes": 3, "purpose": "batch"})

    c = client_with(handler)
    p = tmp_path / "lines.jsonl"
    p.write_bytes(b"abc")
    c.files.create(file=p, purpose="batch")
    c.files.create(file=("named.txt", b"xyz", "text/plain"), purpose="assistants")
    assert b'filename="lines.jsonl"' in seen[0] and b"abc" in seen[0]
    assert b'filename="named.txt"' in seen[1] and b"text/plain" in seen[1] and b"assistants" in seen[1]


def test_settings_come_from_the_environment(monkeypatch):
    monkeypatch.setenv("LLMVEGA_API_KEY", "sk-env")
    monkeypatch.setenv("LLMVEGA_BASE_URL", "http://env-gw:9000/")
    c = llmvega.Client()
    assert (c.api_key, c.base_url) == ("sk-env", "http://env-gw:9000")
    other = c.with_options(max_retries=0, api_key="sk-other")
    assert (other.api_key, other.max_retries, other._http is c._http) == ("sk-other", 0, True)
