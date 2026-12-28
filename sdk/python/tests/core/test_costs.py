"""Prices and token counts from the built-in catalog."""

import pytest

import llmvega


def test_catalog_prices_and_limits():
    info = llmvega.get_model_info("gpt-4o")
    assert info["provider"] == "openai" and info["max_input_tokens"] > 0
    assert llmvega.get_max_tokens("gpt-4o") == info["max_output_tokens"]
    prompt, completion = llmvega.cost_per_token("gpt-4o", prompt_tokens=1000, completion_tokens=100)
    rates = info["prices"]
    assert prompt == pytest.approx(1000 * float(rates["input_cost_per_token"]))
    assert completion == pytest.approx(100 * float(rates["output_cost_per_token"]))
    assert llmvega.completion_cost(model="gpt-4o", prompt_tokens=1000, completion_tokens=100) == pytest.approx(
        prompt + completion)
    assert llmvega.supports_function_calling("gpt-4o") and llmvega.supports_vision("gpt-4o")
    assert not llmvega.supports("no-such-model", "vision")
    assert "gpt-4o" in llmvega.model_cost and len(llmvega.model_cost) > 1000
    with pytest.raises(KeyError):
        llmvega.get_model_info("no-such-model")


def test_registered_prices_come_first():
    llmvega.register_model({"house-model": {"provider": "openai", "input_cost_per_token": 0.5,
                                             "output_cost_per_token": 1, "max_output_tokens": 77,
                                             "supports_vision": True}})
    try:
        assert llmvega.cost_per_token("house-model", 2, 3) == (1.0, 3.0)
        assert llmvega.get_max_tokens("house-model") == 77
        assert llmvega.supports_vision("house-model")
        assert "house-model" in llmvega.model_cost
    finally:
        del llmvega.model_cost["house-model"]


def test_an_answers_reported_cost_is_its_cost():
    answer = llmvega.types.ChatCompletion.model_validate({"model": "gpt-4o", "choices": [],
                                                           "usage": {"prompt_tokens": 10, "completion_tokens": 2}})
    expected = llmvega.completion_cost(model="gpt-4o", prompt_tokens=10, completion_tokens=2)
    assert llmvega.completion_cost(answer) == pytest.approx(expected)
    answer._meta = llmvega.ResponseMeta(cost=0.25)
    assert llmvega.completion_cost(answer) == 0.25


def test_token_counts_are_estimates():
    assert llmvega.token_counter(text="abcdefgh") == 2
    msgs = [{"role": "user", "content": "abcdefgh"}, {"role": "assistant", "content": [{"type": "text", "text": "abcd"}]}]
    assert llmvega.token_counter(messages=msgs) == 3 + (4 + 2) + (4 + 1)
