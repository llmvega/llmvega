"""The router built into the package, against the mock provider with no gateway: routing,
retries and fallbacks, errors, streams, costs, callbacks, budgets, and the one-call functions."""

import json
import os

import pytest

import llmvega

MOCK = os.environ["LV_MOCK_URL"]
OA = f"{MOCK}/v1"
HI = [{"role": "user", "content": "hello core"}]
PRICED = {"input_cost_per_token": "0.001", "output_cost_per_token": "0.002"}


def deployment(group, model, **kw):
    return {"model_name": group, "provider": "openai", "model": model, "api_base": OA, "api_key": "mock-key", **kw}


@pytest.fixture(scope="module")
def router():
    return llmvega.Router(
        model_list=[
            deployment("gpt", "mock-gpt", id="gpt-1", prices=PRICED),
            deployment("broken", "mock-fail-503"),
            deployment("tiny", "mock-context"),
            deployment("big", "mock-gpt", id="big-1"),
            deployment("limited", "mock-fail-429"),
            deployment("embed", "mock-words"),
            deployment("images", "mock-image"),
            deployment("voice", "mock-tts"),
            deployment("mod", "omni-moderation-latest"),
            {"model_name": "ocr", "provider": "mistral", "model": "mistral-ocr-latest", "api_base": OA,
             "api_key": "mock-key"},
            {"model_name": "rank", "provider": "cohere", "model": "mock-rerank", "api_base": MOCK, "api_key": "mock-key"},
        ],
        fallbacks={"broken": ["gpt"]},
        context_window_fallbacks={"tiny": ["big"]},
        num_retries=1,
        retry_backoff=0.001,
    )


def test_chat_is_routed_and_priced_in_process(router):
    assert set(router.model_names()) >= {"gpt", "broken", "embed"}
    reply = router.chat.completions.create(model="gpt", messages=HI)
    assert reply.text == "Echo: hello core"
    meta = reply.response_meta
    assert (meta.model_group, meta.deployment_id) == ("gpt", "gpt-1")
    # Two prompt words and three answer words, at the prices given.
    assert meta.cost == pytest.approx(reply.usage.prompt_tokens * 0.001 + reply.usage.completion_tokens * 0.002)


def test_failures_fall_back_or_are_raised_as_their_kind(router):
    reply = router.chat.completions.create(model="broken", messages=HI)
    assert reply.response_meta.model_group == "gpt" and reply.response_meta.fallbacks == ["gpt"]
    assert router.chat.completions.create(model="tiny", messages=HI).response_meta.model_group == "big"
    with pytest.raises(llmvega.RateLimitError) as caught:
        router.chat.completions.create(model="limited", messages=HI)
    assert caught.value.code == "rate_limited" and caught.value.provider == "openai"
    with pytest.raises(llmvega.NotFoundError):
        router.chat.completions.create(model="nowhere", messages=HI)


def test_a_stream_reads_chunk_by_chunk_with_its_cost_at_the_end(router):
    stream = router.chat.completions.create(model="gpt", messages=HI, stream=True, stream_options={"include_usage": True})
    chunks = list(stream)
    whole = llmvega.stream_chunk_builder(chunks)
    assert whole.text == "Echo: hello core" and whole.usage.completion_tokens == 3
    assert stream.response_meta.cost and stream.response_meta.cost > 0


def test_other_calls(router):
    emb = router.embeddings.create(model="embed", input=["one two", "three"])
    assert len(emb.data) == 2 and emb.response_meta.model_group == "embed"
    images = router.images.generate(model="images", prompt="a boat")
    assert images.data
    audio = router.audio.speech.create(model="voice", input="hi there", voice="alloy")
    assert isinstance(audio, bytes) and audio
    assert router.moderations.create(model="mod", input="fine words").results
    doc = "data:application/pdf;base64,cGFnZSBvbmUMcGFnZSB0d28="
    assert router.ocr.process(model="ocr", document=doc).text == "page one\n\npage two"
    ranked = router.rerank.create(model="rank", query="boats", documents=["a boat", "a car"])
    assert len(ranked.results) == 2


async def test_the_async_router():
    r = llmvega.AsyncRouter(model_list=[deployment("gpt", "mock-gpt", prices=PRICED), deployment("tiny", "mock-context")])
    reply = await r.chat.completions.create(model="gpt", messages=HI)
    assert reply.text == "Echo: hello core" and reply.response_meta.cost
    stream = await r.chat.completions.create(model="gpt", messages=HI, stream=True)
    assert llmvega.stream_chunk_builder([c async for c in stream]).text == "Echo: hello core"
    with pytest.raises(llmvega.ContextWindowExceededError):
        await r.chat.completions.create(model="tiny", messages=HI)


def test_callbacks_run_in_order_and_never_fail_the_call():
    seen = []

    class Log(llmvega.CustomLogger):
        def log_pre_api_call(self, kwargs):
            seen.append(("pre", kwargs["model"]))

        def log_success_event(self, kwargs, response, start, end):
            seen.append(("ok", response.text, end >= start))

        def log_failure_event(self, kwargs, exception, start, end):
            seen.append(("fail", type(exception).__name__))

    def broken(kwargs, response, start, end):
        raise RuntimeError("a callback that fails")

    llmvega.success_callback.append(broken)
    try:
        r = llmvega.Router(model_list=[deployment("gpt", "mock-gpt"), deployment("tiny", "mock-context")],
                            callbacks=[Log()])
        r.chat.completions.create(model="gpt", messages=HI)
        with pytest.raises(llmvega.ContextWindowExceededError):
            r.chat.completions.create(model="tiny", messages=HI)
        list(r.chat.completions.create(model="gpt", messages=HI, stream=True))
    finally:
        llmvega.success_callback.remove(broken)
    assert seen == [("pre", "gpt"), ("ok", "Echo: hello core", True), ("pre", "tiny"),
                    ("fail", "ContextWindowExceededError"), ("pre", "gpt"), ("ok", "Echo: hello core", True)]


def test_a_users_budget_is_kept_and_enforced(tmp_path):
    budgets = llmvega.BudgetManager(path=str(tmp_path / "budgets.json"))
    budgets.create_budget(total_budget=0.01, user="alice", duration="daily")
    r = llmvega.Router(model_list=[deployment("gpt", "mock-gpt", prices=PRICED)], budget_manager=budgets)
    r.chat.completions.create(model="gpt", messages=HI, user="alice")
    spent = budgets.get_current_cost("alice")
    assert spent == pytest.approx(0.008)
    r.chat.completions.create(model="gpt", messages=HI, user="alice")
    with pytest.raises(llmvega.BudgetExceededError):
        r.chat.completions.create(model="gpt", messages=HI, user="alice")
    # Someone without a budget is not held to one; the budgets outlive the process.
    r.chat.completions.create(model="gpt", messages=HI, user="bob")
    assert llmvega.BudgetManager(path=str(tmp_path / "budgets.json")).get_current_cost("alice") == pytest.approx(0.016)
    budgets.reset_cost("alice")
    r.chat.completions.create(model="gpt", messages=HI, user="alice")


def test_one_call_functions_name_the_provider_in_the_model():
    reply = llmvega.completion(model="openai/mock-gpt", messages=HI, api_base=OA, api_key="mock-key")
    assert reply.text == "Echo: hello core"
    again = llmvega.completion(model="openai/mock-gpt", messages=HI, api_base=OA, api_key="mock-key")
    assert again.text == reply.text
    emb = llmvega.embedding(model="openai/mock-words", input="a b c", api_base=OA, api_key="mock-key")
    assert emb.data
    with pytest.raises(ValueError, match="provider/model"):
        llmvega.completion(model="mock-gpt", messages=HI)
    with pytest.raises(llmvega.AuthenticationError):
        llmvega.completion(model="openai/mock-gpt", messages=HI, api_base=OA, api_key="wrong-key", num_retries=0)


async def test_async_one_call_function():
    reply = await llmvega.acompletion(model="openai/mock-gpt", messages=HI, api_base=OA, api_key="mock-key")
    assert reply.text == "Echo: hello core"


def test_a_whole_gateway_configuration_can_be_given(tmp_path):
    cfg = {"model_groups": [{"name": "gpt", "deployments": [
        {"provider": "openai", "model": "mock-gpt", "api_base": OA, "api_key": "${env:MOCK_KEY_FOR_TEST}"}]}]}
    os.environ["MOCK_KEY_FOR_TEST"] = "mock-key"
    path = tmp_path / "llmvega.yaml"
    path.write_text(json.dumps({**cfg, "auth": {"allow_unauthenticated": True}}))
    for config in (cfg, str(path)):
        assert llmvega.Router(config=config).chat.completions.create(model="gpt", messages=HI).text == "Echo: hello core"
    with pytest.raises(llmvega.LLMVegaError):
        llmvega.Router(model_list=[{"model_name": "x", "provider": "no-such-provider", "model": "m"}])
    with pytest.raises(ValueError):
        llmvega.Router(model_list=[{"model_name": "x", "model": "no-provider"}])
