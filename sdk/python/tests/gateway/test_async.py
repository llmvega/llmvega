"""The async client against the gateway: the same calls, awaited."""

import pytest

import llmvega

from .conftest import BASE_URL

HI = [{"role": "user", "content": "async hello"}]


async def test_async_calls_streams_pages_and_polls(key, master):
    async with llmvega.AsyncClient(base_url=BASE_URL, api_key=key, max_retries=0) as c:
        reply = await c.chat.completions.create(model="gpt", messages=HI)
        assert reply.text == "Echo: async hello" and reply.response_meta.model_group == "gpt"
        stream = await c.chat.completions.create(model="gpt", messages=HI, stream=True)
        assert llmvega.stream_chunk_builder([ch async for ch in stream]).text == "Echo: async hello"
        video = await c.videos.create_and_poll(prompt="waves", seconds=4, interval=0.05)
        assert (video.status, video.cost) == ("completed", "0.4")
        with pytest.raises(llmvega.ContextWindowExceededError):
            await c.chat.completions.create(model="tiny", messages=HI)
    async with llmvega.AsyncClient(base_url=BASE_URL, api_key=master.api_key, max_retries=0) as admin:
        keys = await admin.admin.keys.list_all(page_size=1)
        assert len(keys) >= 1
