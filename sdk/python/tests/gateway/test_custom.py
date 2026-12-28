"""The gateway in front of a provider of one's own (`custom_llm`), served by the SDK on the port
scripts/sdk-test.sh configured for the `mine` model group."""

import os

import pytest

import llmvega
from llmvega import custom


class Echo(llmvega.CustomLLM):
    def completion(self, request):
        return {"choices": [{"message": {"content": f"{request['model']} says {request['messages'][-1]['content']}"}}],
                "usage": {"prompt_tokens": 3, "completion_tokens": 3, "total_tokens": 6}}

    def streaming(self, request):
        for part in ["a", "b", "c"]:
            yield {"choices": [{"delta": {"content": part}}]}
        yield {"choices": [{"delta": {}, "finish_reason": "stop"}],
               "usage": {"prompt_tokens": 3, "completion_tokens": 3, "total_tokens": 6}}

    def image_generation(self, request):
        return {"data": [{"url": "https://img/" + request["prompt"]}]}


@pytest.fixture(scope="module", autouse=True)
def served():
    server = custom.serve(Echo(), port=int(os.environ["LV_CUSTOM_PORT"]), api_key="custom-secret", background=True)
    yield
    server.shutdown()
    server.server_close()


def test_the_gateway_calls_a_provider_of_ones_own(client):
    reply = client.chat.completions.create(model="mine", messages=[{"role": "user", "content": "hi"}])
    assert reply.text == "echo-1 says hi"
    assert reply.usage.total_tokens == 6
    assert reply.response_meta.model_group == "mine"
    with client.chat.completions.create(model="mine", messages=[{"role": "user", "content": "hi"}], stream=True) as s:
        assert "".join(c.choices[0].delta.content or "" for c in s) == "abc"
    images = client.images.generate(model="mine", prompt="owl")
    assert images.data[0].url == "https://img/owl"
