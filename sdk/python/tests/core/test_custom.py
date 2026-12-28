"""A provider of one's own served over HTTP, used by the built-in router as provider `custom_llm`."""

import pytest

import llmvega
from llmvega import custom


class Echo(llmvega.CustomLLM):
    def completion(self, request):
        return {"choices": [{"message": {"content": "own: " + request["messages"][-1]["content"]}}],
                "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6}}

    def embedding(self, request):
        return {"data": [{"embedding": [1.0, 2.0]}], "usage": {"prompt_tokens": 1, "total_tokens": 1}}


@pytest.fixture(scope="module")
def router():
    server = custom.serve(Echo(), port=0, api_key="k-own", background=True)
    base = f"http://127.0.0.1:{server.server_address[1]}/v1"
    yield llmvega.Router(model_list=[
        {"model_name": "own", "provider": "custom_llm", "model": "echo-1", "api_base": base, "api_key": "k-own",
         "prices": {"input_cost_per_token": "0.01", "output_cost_per_token": "0.02"}},
        {"model_name": "wrong-key", "provider": "custom_llm", "model": "echo-1", "api_base": base, "api_key": "nope"},
    ], num_retries=0)
    server.shutdown()
    server.server_close()


def test_the_router_calls_a_served_custom_llm(router):
    reply = router.chat.completions.create(model="own", messages=[{"role": "user", "content": "hi"}])
    assert reply.choices[0].message.content == "own: hi"
    assert reply.response_meta.cost == pytest.approx(0.08)
    with router.chat.completions.create(model="own", messages=[{"role": "user", "content": "yo"}], stream=True) as s:
        text = "".join(c.choices[0].delta.content or "" for c in s)
    assert text == "own: yo"
    out = router.embeddings.create(model="own", input="x")
    assert out.data[0].embedding == [1.0, 2.0]
    with pytest.raises(llmvega.AuthenticationError):
        router.chat.completions.create(model="wrong-key", messages=[{"role": "user", "content": "hi"}])
