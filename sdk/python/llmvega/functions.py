"""One-call functions for calling a provider's model by name, without setting up a router:

    reply = llmvega.completion(model="openai/gpt-4o", messages=[{"role": "user", "content": "Hi"}])

The model is written ``provider/model``. The key is ``api_key``, or the provider's usual
environment variable. Each distinct model, key and address gets its own router, made on first
use and kept, so retries, cooldowns and connection pools carry over from call to call. Every
async function is the same call, to be awaited.
"""

from __future__ import annotations

import threading
from typing import Any, Dict, Mapping, Optional, Sequence, Tuple

from . import custom
from .router import AsyncRouter, Router

__all__ = [
    "completion", "acompletion", "embedding", "aembedding", "image_generation", "aimage_generation",
    "speech", "aspeech", "rerank", "arerank", "moderation", "amoderation", "responses", "aresponses",
    "ocr", "aocr",
]

_lock = threading.Lock()
_routers: Dict[Tuple[Any, ...], Any] = {}


def _router(is_async: bool, model: str, api_key: Optional[str], api_base: Optional[str], extra: Mapping[str, Any],
            num_retries: Optional[int], timeout: Optional[float]) -> Any:
    if "/" not in model:
        raise ValueError(f"write the model as `provider/model`, such as `openai/{model}`")
    deployment = {"model_name": model, "model": model, "api_key": api_key, "api_base": api_base, **extra}
    key = (is_async, model, api_key, api_base, tuple(sorted((k, repr(v)) for k, v in extra.items())), num_retries,
           timeout)
    with _lock:
        r = _routers.get(key)
        if r is None:
            cls = AsyncRouter if is_async else Router
            r = _routers[key] = cls([deployment], num_retries=num_retries, timeout=timeout)
        return r


def _split(params: Dict[str, Any]) -> Tuple[Dict[str, Any], Dict[str, Any]]:
    """Router settings, and the request's own parameters."""
    setup = {k: params.pop(k, None) for k in ("api_key", "api_base", "num_retries", "timeout")}
    setup["extra"] = {k: params.pop(k) for k in ("api_version", "region", "credentials", "headers") if k in params}
    return setup, params


def _call(is_async: bool, model: str, params: Dict[str, Any], use: Any) -> Any:
    s, params = _split(params)
    r = _router(is_async, model, s["api_key"], s["api_base"], s["extra"], s["num_retries"], s["timeout"])
    return use(r, params)


def _custom(is_async: bool, kind: str, model: str, params: Dict[str, Any]) -> Any:
    """A call to a provider of your own (``llmvega.custom_provider_map``), or None."""
    if custom.handler_for(model) is None:
        return None
    _split(params)  # router settings mean nothing to a handler
    return (custom.acall if is_async else custom.call)(kind, model, params)


def completion(*, model: str, messages: Sequence[Mapping[str, Any]], **params: Any) -> Any:
    """A chat completion (or, with ``stream=True``, its chunks)."""
    own = _custom(False, "completion", model, dict(params, messages=list(messages)))
    if own is not None:
        return own
    return _call(False, model, params, lambda r, p: r.chat.completions.create(model=model, messages=messages, **p))


def acompletion(*, model: str, messages: Sequence[Mapping[str, Any]], **params: Any) -> Any:
    own = _custom(True, "completion", model, dict(params, messages=list(messages)))
    if own is not None:
        return own
    return _call(True, model, params, lambda r, p: r.chat.completions.create(model=model, messages=messages, **p))


def embedding(*, model: str, input: Any, **params: Any) -> Any:
    own = _custom(False, "embedding", model, dict(params, input=input))
    if own is not None:
        return own
    return _call(False, model, params, lambda r, p: r.embeddings.create(model=model, input=input, **p))


def aembedding(*, model: str, input: Any, **params: Any) -> Any:
    own = _custom(True, "embedding", model, dict(params, input=input))
    if own is not None:
        return own
    return _call(True, model, params, lambda r, p: r.embeddings.create(model=model, input=input, **p))


def image_generation(*, model: str, prompt: str, **params: Any) -> Any:
    own = _custom(False, "image_generation", model, dict(params, prompt=prompt))
    if own is not None:
        return own
    return _call(False, model, params, lambda r, p: r.images.generate(model=model, prompt=prompt, **p))


def aimage_generation(*, model: str, prompt: str, **params: Any) -> Any:
    own = _custom(True, "image_generation", model, dict(params, prompt=prompt))
    if own is not None:
        return own
    return _call(True, model, params, lambda r, p: r.images.generate(model=model, prompt=prompt, **p))


def speech(*, model: str, input: str, voice: str, **params: Any) -> Any:
    return _call(False, model, params, lambda r, p: r.audio.speech.create(model=model, input=input, voice=voice, **p))


def aspeech(*, model: str, input: str, voice: str, **params: Any) -> Any:
    return _call(True, model, params, lambda r, p: r.audio.speech.create(model=model, input=input, voice=voice, **p))


def rerank(*, model: str, query: str, documents: Sequence[Any], **params: Any) -> Any:
    return _call(False, model, params, lambda r, p: r.rerank.create(model=model, query=query, documents=documents, **p))


def arerank(*, model: str, query: str, documents: Sequence[Any], **params: Any) -> Any:
    return _call(True, model, params, lambda r, p: r.rerank.create(model=model, query=query, documents=documents, **p))


def moderation(*, model: str, input: Any, **params: Any) -> Any:
    return _call(False, model, params, lambda r, p: r.moderations.create(model=model, input=input, **p))


def amoderation(*, model: str, input: Any, **params: Any) -> Any:
    return _call(True, model, params, lambda r, p: r.moderations.create(model=model, input=input, **p))


def responses(*, model: str, input: Any, **params: Any) -> Any:
    return _call(False, model, params, lambda r, p: r.responses.create(model=model, input=input, **p))


def aresponses(*, model: str, input: Any, **params: Any) -> Any:
    return _call(True, model, params, lambda r, p: r.responses.create(model=model, input=input, **p))


def ocr(*, model: str, document: Any, **params: Any) -> Any:
    return _call(False, model, params, lambda r, p: r.ocr.process(model=model, document=document, **p))


def aocr(*, model: str, document: Any, **params: Any) -> Any:
    return _call(True, model, params, lambda r, p: r.ocr.process(model=model, document=document, **p))
