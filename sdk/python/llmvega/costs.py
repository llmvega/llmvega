"""Prices and token counts, from the catalog built into the package (the gateway's own).

Models are named as the catalog names them (``gpt-4o``, ``anthropic/claude-sonnet-4``), with
``provider`` to pick one provider's price of a model several sell. Prices you add with
:func:`register_model` are looked up first.
"""

from __future__ import annotations

import json
from decimal import Decimal
from typing import Any, Dict, Mapping, MutableMapping, Optional, Sequence, Tuple

__all__ = [
    "model_cost",
    "register_model",
    "get_model_info",
    "cost_per_token",
    "completion_cost",
    "token_counter",
    "get_max_tokens",
    "supports",
    "supports_vision",
    "supports_function_calling",
    "supports_parallel_function_calling",
    "supports_reasoning",
    "supports_response_schema",
    "supports_prompt_caching",
    "supports_pdf_input",
    "supports_audio_input",
    "supports_web_search",
]

#: Prices added by :func:`register_model`, looked up before the catalog.
_registered: Dict[str, Dict[str, Any]] = {}

_ENTRY_FIELDS = ("provider", "mode", "max_input_tokens", "max_output_tokens", "prices", "supports", "tiers",
                 "search_context_cost_per_query", "result_tiers")


def _core():
    from .router import _core as core

    return core()


class _Catalog(MutableMapping):
    """Every model's price entry by name: the catalog, with what was registered on top."""

    def __init__(self) -> None:
        self._base: Optional[Dict[str, Any]] = None

    def _all(self) -> Dict[str, Any]:
        if self._base is None:
            self._base = json.loads(_core().catalog_json())
        return self._base

    def __getitem__(self, key: str) -> Dict[str, Any]:
        if key in _registered:
            return _registered[key]
        return self._all()[key]

    def __setitem__(self, key: str, value: Mapping[str, Any]) -> None:
        register_model({key: value})

    def __delitem__(self, key: str) -> None:
        del _registered[key]

    def __iter__(self):
        return iter({**self._all(), **_registered})

    def __len__(self) -> int:
        return len({**self._all(), **_registered})


#: Every model's price entry, by name.
model_cost = _Catalog()


def _normalized(entry: Mapping[str, Any]) -> Dict[str, Any]:
    """An entry in the catalog's shape: prices as strings under ``prices``; a flat
    ``input_cost_per_token`` and the like are moved there."""
    out: Dict[str, Any] = {k: v for k, v in entry.items() if k in _ENTRY_FIELDS}
    prices = {k: str(v) for k, v in (entry.get("prices") or {}).items()}
    for k, v in entry.items():
        if k not in _ENTRY_FIELDS and ("cost" in k) and v is not None:
            prices[k] = str(v)
    out["prices"] = prices
    out.setdefault("provider", "")
    supports = list(out.get("supports") or [])
    for k, v in entry.items():
        if k.startswith("supports_") and v:
            supports.append(k[len("supports_"):])
    out["supports"] = supports
    return out


def register_model(entries: Mapping[str, Mapping[str, Any]]) -> None:
    """Adds or replaces prices: ``{"my-model": {"provider": "openai", "input_cost_per_token": 1e-6,
    "output_cost_per_token": 2e-6, "max_output_tokens": 4096}}``."""
    for name, entry in entries.items():
        _registered[name] = _normalized(entry)


def get_model_info(model: str, provider: Optional[str] = None) -> Dict[str, Any]:
    """A model's catalog entry: provider, mode, token limits, prices and what it supports.
    Raises ``KeyError`` for a model the catalog lacks."""
    if model in _registered and (provider is None or _registered[model].get("provider") in ("", provider)):
        return {"key": model, **_registered[model]}
    if provider is None and "/" in model and model not in model_cost:
        p, m = model.split("/", 1)
        found = _core().model_info(m, p)
        if found is not None:
            return json.loads(found)
    found = _core().model_info(model, provider)
    if found is None:
        raise KeyError(f"no price for `{model}`" + (f" from `{provider}`" if provider else ""))
    return json.loads(found)


def _cost(entry: Mapping[str, Any], usage: Mapping[str, Any], **kw: Any) -> Dict[str, Any]:
    return json.loads(_core().cost_of(json.dumps(dict(entry)), json.dumps(dict(usage)), **kw))


def cost_per_token(
    model: str,
    prompt_tokens: int = 0,
    completion_tokens: int = 0,
    *,
    provider: Optional[str] = None,
    cache_read_tokens: int = 0,
    service_tier: Optional[str] = None,
) -> Tuple[float, float]:
    """What ``prompt_tokens`` in and ``completion_tokens`` out cost, as ``(prompt, completion)``
    dollars."""
    entry = get_model_info(model, provider)
    c = _cost(entry, {"prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens,
                      "cache_read_tokens": cache_read_tokens}, service_tier=service_tier)
    prompt = Decimal(str(c.get("input", "0"))) + Decimal(str(c.get("cache_read", "0"))) + Decimal(
        str(c.get("cache_write", "0")))
    return float(prompt), float(Decimal(str(c.get("output", "0"))))


def completion_cost(
    completion_response: Any = None,
    *,
    model: Optional[str] = None,
    provider: Optional[str] = None,
    prompt_tokens: Optional[int] = None,
    completion_tokens: Optional[int] = None,
    seconds: Optional[float] = None,
    images: int = 0,
    characters: int = 0,
    pages: int = 0,
    queries: int = 0,
    service_tier: Optional[str] = None,
) -> float:
    """What a call cost, in dollars. For an answer from the gateway or the router this is the cost
    they reported; otherwise it is worked out from ``model`` and the usage given (or the
    answer's)."""
    meta = getattr(completion_response, "response_meta", None)
    if meta is not None and meta.cost is not None and model is None:
        return float(meta.cost)
    usage: Dict[str, Any] = {}
    if completion_response is not None:
        u = getattr(completion_response, "usage", None)
        if u is not None:
            usage = u.model_dump() if hasattr(u, "model_dump") else dict(u)
        model = model or getattr(completion_response, "model", None)
    if prompt_tokens is not None:
        usage["prompt_tokens"] = prompt_tokens
    if completion_tokens is not None:
        usage["completion_tokens"] = completion_tokens
    if not model:
        raise ValueError("give `model`, or an answer that names it")
    entry = get_model_info(model, provider)
    c = _cost(entry, usage, seconds=str(seconds) if seconds is not None else None, images=images,
              characters=characters, pages=pages, queries=queries, service_tier=service_tier)
    return float(Decimal(str(c.get("total", "0"))))


def _text_of(content: Any) -> str:
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return " ".join(_text_of(p.get("text", "")) if isinstance(p, dict) else str(p) for p in content)
    return "" if content is None else str(content)


def token_counter(
    model: Optional[str] = None, *, messages: Optional[Sequence[Mapping[str, Any]]] = None, text: Optional[str] = None
) -> int:
    """About how many tokens a prompt is: four characters to a token, plus a few for each
    message's framing. An estimate, as the gateway makes when a provider reports none; the
    provider's own count is what it bills."""
    core = _core()
    if text is not None:
        return int(core.estimate_tokens(text))
    total = 3 if messages else 0
    for m in messages or []:
        total += 4 + int(core.estimate_tokens(_text_of(m.get("content"))))
        if m.get("name"):
            total += 1
        for call in m.get("tool_calls") or []:
            total += int(core.estimate_tokens(json.dumps(call)))
    return total


def get_max_tokens(model: str, provider: Optional[str] = None) -> Optional[int]:
    """The most tokens the model writes in one answer, as the catalog says."""
    return get_model_info(model, provider).get("max_output_tokens")


def supports(model: str, capability: str, provider: Optional[str] = None) -> bool:
    """Whether the catalog lists ``capability`` (such as ``vision`` or ``function_calling``) for
    the model; ``False`` for a model it lacks."""
    try:
        return capability in (get_model_info(model, provider).get("supports") or [])
    except KeyError:
        return False


def _supports(capability: str):
    def check(model: str, provider: Optional[str] = None) -> bool:
        return supports(model, capability, provider)

    check.__name__ = f"supports_{capability}"
    check.__doc__ = f"Whether the model supports {capability.replace('_', ' ')}, as the catalog says."
    return check


supports_vision = _supports("vision")
supports_function_calling = _supports("function_calling")
supports_parallel_function_calling = _supports("parallel_function_calling")
supports_reasoning = _supports("reasoning")
supports_response_schema = _supports("response_schema")
supports_prompt_caching = _supports("prompt_caching")
supports_pdf_input = _supports("pdf_input")
supports_audio_input = _supports("audio_input")
supports_web_search = _supports("web_search")
