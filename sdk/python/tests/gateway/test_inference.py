"""The client against a real gateway in front of the mock provider: every part of the inference
API it covers, answers typed, and failures raised as their kind."""

import base64
import json
import time

import httpx
import pytest

import llmvega


HI = [{"role": "user", "content": "hello there"}]


def test_chat_answers_typed_with_what_the_gateway_said(client):
    reply = client.chat.completions.create(model="gpt", messages=HI, temperature=0)
    assert reply.text == "Echo: hello there"
    assert reply.choices[0].finish_reason == "stop"
    assert reply.usage.completion_tokens == 3
    meta = reply.response_meta
    assert (meta.model_group, meta.deployment_id, meta.attempts) == ("gpt", "gpt-1", 1)
    assert meta.call_id and meta.cost and meta.cost > 0


def test_a_streamed_chat_is_put_back_together(client):
    with client.chat.completions.create(model="gpt", messages=HI, stream=True,
                                        stream_options={"include_usage": True}) as stream:
        chunks = list(stream)
    whole = llmvega.stream_chunk_builder(chunks)
    assert whole.text == "Echo: hello there"
    assert whole.usage is not None and whole.usage.completion_tokens == 3


def test_tool_calls_come_back_typed(client):
    tools = [{"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object"}}}]
    reply = client.chat.completions.create(model="tools", messages=HI, tools=tools)
    call = reply.choices[0].message.tool_calls[0]
    assert call.function.name == "get_weather"
    assert json.loads(call.function.arguments) == {"location": "Paris"}


def test_other_apis(client):
    emb = client.embeddings.create(model="embed", input=["one two", "three"])
    assert len(emb.data) == 2 and len(emb.data[0].embedding) > 0
    msg = client.messages.create(model="claude", messages=HI, max_tokens=20)
    assert msg.content[0]["text"] == "Echo: hello there"
    assert "gpt" in [m.id for m in client.models.list()]
    resp = client.responses.create(model="gpt", input="hello there")
    assert resp.id and resp.status


def test_failures_are_raised_as_their_kind(client, master):
    with pytest.raises(llmvega.ContextWindowExceededError) as caught:
        client.chat.completions.create(model="tiny", messages=HI)
    assert caught.value.code == "context_window_exceeded" and caught.value.call_id
    with pytest.raises(llmvega.RateLimitError):
        client.chat.completions.create(model="limited", messages=HI)
    with pytest.raises(llmvega.APIStatusError) as caught:
        client.chat.completions.create(model="no-such-model", messages=HI)
    assert caught.value.status_code in (400, 404)
    with pytest.raises(llmvega.AuthenticationError):
        client.with_options(api_key="sk-not-a-key").models.list()
    with pytest.raises(llmvega.APIConnectionError):
        client.with_options(base_url="http://127.0.0.1:1", http_client=httpx.Client()).models.list()


def test_files_and_batches(client):
    line = {"custom_id": "r1", "method": "POST", "url": "/v1/chat/completions",
            "body": {"model": "gpt", "messages": HI}}
    f = client.files.create(file=("requests.jsonl", json.dumps(line).encode() + b"\n"), purpose="batch")
    assert f.id.startswith("file-") and f.purpose == "batch"
    assert client.files.retrieve(f.id).filename == "requests.jsonl"
    assert f.id in [x.id for x in client.files.list(purpose="batch")]
    batch = client.batches.create(input_file_id=f.id, endpoint="/v1/chat/completions")
    for _ in range(100):
        batch = client.batches.retrieve(batch.id)
        if batch.status in ("completed", "failed") and batch.usage:
            break
        time.sleep(0.2)
    assert batch.status == "completed" and batch.output_file_id
    out = client.files.content(batch.output_file_id)
    assert b"Echo: hello there" in out
    assert batch.id in [b.id for b in client.batches.list()]
    assert client.files.delete(f.id).deleted


def test_vector_stores_search_ocr(client):
    f = client.files.create(file=("notes.txt", b"The harbour opens at dawn. Ferries leave hourly."), purpose="assistants")
    store = client.vector_stores.create(name="notes")
    added = client.vector_stores.files.create_and_poll(store.id, file_id=f.id, interval=0.05)
    assert added.status == "completed", added
    hits = client.vector_stores.search(store.id, query="when do ferries leave")
    assert len(hits) >= 1 and "Ferries" in hits.data[0].content[0]["text"]
    assert client.vector_stores.delete(store.id).deleted

    assert "web" in [t.name for t in client.search.tools.list()]
    found = client.search.create(search_tool_name="web", query="rust", max_results=2)
    assert [r.title for r in found.results] == ["Result 1 for rust", "Result 2 for rust"]

    doc = "data:application/pdf;base64," + base64.b64encode(b"page one\fpage two").decode()
    read = client.ocr.process(model="ocr", document={"type": "document_url", "document_url": doc})
    assert read.text == "page one\n\npage two" and read.usage_info["pages_processed"] == 2
    pdf = client.files.create(file=("scan.pdf", b"only page"), purpose="assistants")
    assert client.ocr.process(model="ocr", document=pdf.id).text == "only page"


def test_videos(client):
    video = client.videos.create_and_poll(prompt="a lighthouse", model="sora-2", seconds=8, interval=0.05)
    assert (video.status, video.cost) == ("completed", "0.8")
    assert client.videos.download_content(video.id).endswith(b" video")
    content = client.videos.download_content(video.id, variant="thumbnail")
    assert content.startswith(b"MOCKVIDEO ") and content.endswith(b" thumbnail")
    remix = client.videos.remix(video.id, prompt="at night")
    assert remix.remixed_from_video_id == video.id
    assert [v.id for v in client.videos.list(order="asc")] == [video.id, remix.id]
    assert client.videos.delete(remix.id).deleted
    failed = client.videos.create_and_poll(prompt="this will fail", seconds=4, interval=0.05,
                                           input_reference=("first.png", b"PNG", "image/png"))
    assert failed.status == "failed" and failed.cost == "0"
    with pytest.raises(llmvega.BadRequestError):
        client.videos.download_content(failed.id)
