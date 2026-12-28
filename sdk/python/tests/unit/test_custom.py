"""Providers of one's own: a CustomLLM called in this process through the one-call functions, and
served over HTTP in OpenAI's format."""

import json

import httpx
import pytest

import llmvega
from llmvega import custom


class Echo(llmvega.CustomLLM):
    def completion(self, request):
        if "refuse" in request["messages"][-1]["content"]:
            raise llmvega.CustomLLMError(422, "not that")
        if "crash" in request["messages"][-1]["content"]:
            raise RuntimeError("secret detail")
        text = request["messages"][-1]["content"]
        return {"choices": [{"message": {"content": f"{request['model']}: {text}"}}],
                "usage": {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}}

    def embedding(self, request):
        inputs = request["input"] if isinstance(request["input"], list) else [request["input"]]
        return {"data": [{"embedding": [float(len(t))]} for t in inputs]}


class Streamer(Echo):
    def streaming(self, request):
        for word in ["one ", "two"]:
            yield {"choices": [{"delta": {"content": word}}]}
        yield {"choices": [{"delta": {}, "finish_reason": "stop"}]}

    def image_generation(self, request):
        return {"data": [{"url": f"https://img/{request['prompt']}"}]}


@pytest.fixture(autouse=True)
def registered():
    llmvega.custom_provider_map[:] = [{"provider": "echo", "custom_handler": Echo()},
                                       {"provider": "streamer", "custom_handler": Streamer()}]
    yield
    llmvega.custom_provider_map.clear()


HI = [{"role": "user", "content": "hi"}]


def test_a_registered_provider_answers_in_this_process():
    reply = llmvega.completion(model="echo/m1", messages=HI, api_key="ignored")
    assert reply.choices[0].message.content == "m1: hi"
    assert reply.object == "chat.completion" and reply.id.startswith("chatcmpl-")
    assert reply.choices[0].finish_reason == "stop"
    assert reply.usage.total_tokens == 5
    assert reply.response_meta.model_group == "echo/m1"
    out = llmvega.embedding(model="echo/e", input=["ab", "abcd"])
    assert [d.embedding for d in out.data] == [[2.0], [4.0]]
    assert out.data[1].index == 1
    assert llmvega.image_generation(model="streamer/i", prompt="cat").data[0].url == "https://img/cat"
    with pytest.raises(llmvega.CustomLLMError):
        llmvega.image_generation(model="echo/i", prompt="cat")
    # A provider not registered goes on to the built-in ones.
    assert custom.handler_for("openai/gpt-4o") is None


def test_streams_come_as_typed_chunks_and_whole_from_a_completion():
    chunks = list(llmvega.completion(model="streamer/s", messages=HI, stream=True))
    assert "".join(c.choices[0].delta.content or "" for c in chunks) == "one two"
    assert chunks[-1].choices[0].finish_reason == "stop"
    assert len({c.id for c in chunks}) == 1
    # Without its own streaming, the whole answer comes as one chunk, then its end.
    chunks = list(llmvega.completion(model="echo/s", messages=HI, stream=True))
    assert chunks[0].choices[0].delta.content == "s: hi"
    assert chunks[-1].usage.total_tokens == 5


async def test_async_calls_and_streams():
    reply = await llmvega.acompletion(model="echo/a", messages=HI)
    assert reply.choices[0].message.content == "a: hi"
    stream = await llmvega.acompletion(model="streamer/a", messages=HI, stream=True)
    text = "".join([c.choices[0].delta.content or "" async for c in stream])
    assert text == "one two"
    out = await llmvega.aembedding(model="echo/e", input="abc")
    assert out.data[0].embedding == [3.0]


def test_callbacks_see_in_process_calls():
    seen = []

    class Log(llmvega.CustomLogger):
        def log_success_event(self, kwargs, response, start, end):
            seen.append(("ok", kwargs["model"], response.choices[0].message.content))

        def log_failure_event(self, kwargs, error, start, end):
            seen.append(("failed", kwargs["model"], str(error)))

    llmvega.callbacks.append(Log())
    try:
        llmvega.completion(model="echo/c", messages=HI)
        list(llmvega.completion(model="streamer/c", messages=HI, stream=True))
        with pytest.raises(llmvega.CustomLLMError):
            llmvega.completion(model="echo/c", messages=[{"role": "user", "content": "refuse"}])
    finally:
        llmvega.callbacks.clear()
    assert seen == [("ok", "echo/c", "c: hi"), ("ok", "streamer/c", "one two"), ("failed", "echo/c", "not that")]


def test_a_handler_must_be_a_custom_llm():
    llmvega.custom_provider_map.append({"provider": "bad", "custom_handler": object()})
    with pytest.raises(TypeError):
        llmvega.completion(model="bad/x", messages=HI)


@pytest.fixture
def served():
    server = custom.serve(Streamer(), port=0, api_key="s3cret", background=True)
    base = f"http://127.0.0.1:{server.server_address[1]}"
    try:
        yield base
    finally:
        server.shutdown()
        server.server_close()


def test_served_over_http_in_openais_format(served):
    auth = {"authorization": "Bearer s3cret"}
    r = httpx.post(f"{served}/v1/chat/completions", json={"model": "m", "messages": HI}, headers=auth)
    assert r.status_code == 200
    assert r.json()["choices"][0]["message"] == {"role": "assistant", "content": "m: hi"}
    # Without /v1 too, as an api_base without it would send.
    r = httpx.post(f"{served}/embeddings", json={"model": "e", "input": ["abc"]}, headers=auth)
    assert r.json()["data"] == [{"object": "embedding", "index": 0, "embedding": [3.0]}]
    r = httpx.post(f"{served}/v1/images/generations", json={"model": "i", "prompt": "dog"}, headers=auth)
    assert r.json()["data"][0]["url"] == "https://img/dog"

    with httpx.stream("POST", f"{served}/v1/chat/completions", json={"model": "m", "messages": HI, "stream": True},
                      headers=auth) as r:
        assert r.headers["content-type"] == "text/event-stream"
        events = [line[6:] for line in r.iter_lines() if line.startswith("data: ")]
    assert events[-1] == "[DONE]"
    chunks = [json.loads(e) for e in events[:-1]]
    assert "".join(c["choices"][0]["delta"].get("content", "") for c in chunks) == "one two"
    assert all(c["object"] == "chat.completion.chunk" and c["model"] == "m" for c in chunks)


def test_served_refusals_and_failures(served):
    auth = {"authorization": "Bearer s3cret"}
    assert httpx.post(f"{served}/v1/chat/completions", json={"model": "m", "messages": HI}).status_code == 401
    wrong = {"authorization": "Bearer nope"}
    assert httpx.post(f"{served}/v1/chat/completions", json={"model": "m", "messages": HI}, headers=wrong).status_code == 401
    r = httpx.post(f"{served}/v1/chat/completions", json={"model": "m", "messages": [{"role": "user", "content": "refuse"}]},
                   headers=auth)
    assert (r.status_code, r.json()["error"]["message"]) == (422, "not that")
    r = httpx.post(f"{served}/v1/chat/completions", json={"model": "m", "messages": [{"role": "user", "content": "crash"}]},
                   headers=auth)
    assert r.status_code == 500 and "secret detail" not in r.text
    assert httpx.post(f"{served}/v1/audio/speech", json={}, headers=auth).status_code == 404
    assert httpx.post(f"{served}/v1/chat/completions", content=b"[1]", headers=auth).status_code == 400
    assert httpx.get(f"{served}/health").json() == {"status": "ok"}


def test_closing_the_server_closes_the_connections_clients_keep_open():
    import threading
    import time

    server = custom.serve(Echo(), port=0, background=True)
    with httpx.Client(base_url=f"http://127.0.0.1:{server.server_address[1]}") as client:
        assert client.post("/v1/chat/completions", json={"model": "m", "messages": HI}).status_code == 200
        # The client keeps its connection for the next request, and a thread of the server waits on it.
        server.shutdown()
        server.server_close()
        deadline = time.monotonic() + 5
        while any(t.name.endswith("(process_request_thread)") for t in threading.enumerate()):
            assert time.monotonic() < deadline, "a server thread is still waiting on a kept connection"
            time.sleep(0.05)
