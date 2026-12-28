"""Calling providers straight from Python, without a gateway: the gateway's own router,
provider adapters and prices, built into the package (``llmvega._core``).

    router = llmvega.Router(
        model_list=[
            {"model_name": "gpt", "provider": "openai", "model": "gpt-4o", "api_key": "sk-..."},
            {"model_name": "gpt", "provider": "azure", "model": "gpt4o-prod", "api_base": "https://..."},
        ],
        fallbacks={"gpt": ["claude"]},
        num_retries=2,
    )
    reply = router.chat.completions.create(model="gpt", messages=[...])

Each entry of ``model_list`` is one deployment of the model group ``model_name``, in the
gateway configuration's deployment fields (``provider``, ``model``, ``api_key``, ``api_base``,
``rpm``, ``tpm``, ``weight``, ``prices``, ...). A ``model`` written ``provider/model`` names its
provider. A key left out is read from the provider's usual environment variable.
``config=`` takes a whole gateway configuration instead (a dict, YAML text or a file path);
``${env:NAME}`` in it reads the environment.
"""

from __future__ import annotations

import json
import os
import time
from collections import OrderedDict
from typing import Any, Callable, Dict, List, Mapping, Optional, Sequence, Tuple, Union

from . import hooks as cb
from ._errors import BudgetExceededError, error_from_core
from .types import (
    ChatCompletion,
    ChatCompletionChunk,
    EmbeddingResponse,
    ImagesResponse,
    ModerationResponse,
    OcrResponse,
    RerankResponse,
    Response,
    ResponseMeta,
)

__all__ = ["Router", "AsyncRouter", "RouterStream", "AsyncRouterStream"]

_STRATEGIES = {
    "simple-shuffle": "simple-shuffle",
    "shuffle": "simple-shuffle",
    "round-robin": "round-robin",
    "least-busy": "least-busy",
    "latency-based-routing": "latency-based",
    "latency-based": "latency-based",
    "usage-based-routing": "usage-based",
    "usage-based": "usage-based",
}

_NOT_SENT = ("extra_body", "tags", "priority", "timeout", "user_budget_key")


def _core():
    try:
        from . import _core as core
    except ImportError as e:  # pragma: no cover - only without the built-in core
        raise ImportError(
            "this install of llmvega has no built-in core (llmvega._core); "
            "use llmvega.Client against a gateway, or install the platform wheel"
        ) from e
    return core


def _deployment(entry: Mapping[str, Any]) -> Tuple[str, Dict[str, Any]]:
    entry = dict(entry)
    name = entry.pop("model_name", None) or entry.get("model")
    if not name:
        raise ValueError("each model_list entry needs `model_name` (the group) and `model`")
    params = entry.pop("params", None) or entry.pop("model_params", None) or {}
    entry.update(params)
    model = entry.get("model")
    if not model:
        raise ValueError(f"model_list entry for `{name}` has no `model`")
    if "provider" not in entry:
        if "/" not in model:
            raise ValueError(f"model_list entry for `{name}`: give `provider`, or write the model `provider/{model}`")
        entry["provider"], entry["model"] = model.split("/", 1)
    return name, {k: v for k, v in entry.items() if v is not None}


def build_config(
    model_list: Optional[Sequence[Mapping[str, Any]]] = None,
    *,
    config: Union[None, str, os.PathLike, Mapping[str, Any]] = None,
    routing: Optional[Mapping[str, Any]] = None,
    redis_url: Optional[str] = None,
) -> str:
    """The configuration text the core is built from."""
    if config is not None and model_list is not None:
        raise ValueError("give `model_list` or `config`, not both")
    if config is not None:
        if isinstance(config, Mapping):
            doc: Dict[str, Any] = dict(config)
        else:
            text = str(config)
            if os.path.exists(text):
                with open(text, encoding="utf-8") as f:
                    text = f.read()
            if not routing and not redis_url:
                return text
            raise ValueError("routing settings go in the configuration given as text; pass a dict to combine them")
    else:
        groups: "OrderedDict[str, List[Dict[str, Any]]]" = OrderedDict()
        for entry in model_list or []:
            name, dep = _deployment(entry)
            groups.setdefault(name, []).append(dep)
        if not groups:
            raise ValueError("`model_list` is empty")
        doc = {"model_groups": [{"name": n, "deployments": d} for n, d in groups.items()]}
    # Nothing calls in to the router, so the gateway's own keys do not apply.
    doc.setdefault("auth", {"allow_unauthenticated": True})
    if routing:
        doc["routing"] = {**doc.get("routing", {}), **routing}
    if redis_url:
        doc["redis"] = {"url": redis_url}
    return json.dumps(doc)


def _routing(
    routing_strategy: Optional[str],
    num_retries: Optional[int],
    timeout: Optional[float],
    stream_timeout: Optional[float],
    fallbacks: Optional[Mapping[str, Sequence[str]]],
    context_window_fallbacks: Optional[Mapping[str, Sequence[str]]],
    content_policy_fallbacks: Optional[Mapping[str, Sequence[str]]],
    allowed_fails: Optional[int],
    cooldown_time: Optional[float],
    retry_backoff: Optional[float],
    extra: Optional[Mapping[str, Any]],
) -> Dict[str, Any]:
    r: Dict[str, Any] = dict(extra or {})
    if routing_strategy is not None:
        if routing_strategy not in _STRATEGIES:
            raise ValueError(f"`routing_strategy` is one of {', '.join(sorted(set(_STRATEGIES)))}")
        r["strategy"] = _STRATEGIES[routing_strategy]
    if num_retries is not None:
        r["num_retries"] = num_retries
    if timeout is not None:
        r["timeout_ms"] = int(timeout * 1000)
    if stream_timeout is not None:
        r["stream_timeout_ms"] = int(stream_timeout * 1000)
    if retry_backoff is not None:
        r["retry_backoff_ms"] = int(retry_backoff * 1000)
    if fallbacks:
        r["fallbacks"] = {k: list(v) for k, v in fallbacks.items()}
    if context_window_fallbacks:
        r["context_window_fallbacks"] = {k: list(v) for k, v in context_window_fallbacks.items()}
    if content_policy_fallbacks:
        r["content_policy_fallbacks"] = {k: list(v) for k, v in content_policy_fallbacks.items()}
    if allowed_fails is not None:
        r["allowed_fails"] = allowed_fails
    if cooldown_time is not None:
        r["cooldown_secs"] = cooldown_time
    return r


def _meta(meta_json: str) -> ResponseMeta:
    m = json.loads(meta_json)
    cost = m.get("cost")
    return ResponseMeta(
        model_group=m.get("model_group"),
        deployment_id=m.get("deployment_id"),
        attempts=m.get("attempts"),
        fallbacks=m.get("fallbacks") or [],
        cost=float(cost) if cost is not None else None,
        cost_breakdown=m.get("cost_breakdown"),
    )


def _typed(cls: type, body: Any, meta: ResponseMeta) -> Any:
    obj = cls.model_validate(body)
    obj._meta = meta
    return obj


def _body(params: Dict[str, Any]) -> Dict[str, Any]:
    body = {k: v for k, v in params.items() if v is not None and k not in _NOT_SENT}
    body.update(params.get("extra_body") or {})
    return body


class _Call:
    """One call: what it was asked, for callbacks and budgets."""

    def __init__(self, router: "_RouterBase", call_type: str, body: Dict[str, Any]) -> None:
        self.router = router
        self.call_type = call_type
        self.body = body
        self.user = body.get("user")
        self.kwargs = {"call_type": call_type, "model": body.get("model"), **body}
        self.start = time.time()

    def before(self) -> None:
        bm = self.router.budget_manager
        if bm is not None and self.user is not None and bm.is_over(self.user):
            raise BudgetExceededError(
                f"user `{self.user}` has spent their budget of {bm.get_total_budget(self.user)}",
                body={"error": {"code": "budget_exceeded"}}, status_code=429)
        cb.pre_call(self.router.callbacks, self.kwargs)

    def succeeded(self, result: Any) -> Any:
        meta = getattr(result, "response_meta", None)
        bm = self.router.budget_manager
        if bm is not None and self.user is not None and meta is not None and meta.cost:
            bm.update_cost(self.user, meta.cost)
        cb.success(self.router.callbacks, self.kwargs, result, self.start, time.time())
        return result

    def failed(self, error: BaseException) -> BaseException:
        cb.failure(self.router.callbacks, self.kwargs, error, self.start, time.time())
        return error

    async def asucceeded(self, result: Any) -> Any:
        self.succeeded(result)
        await cb.async_success(self.router.callbacks, self.kwargs, result, self.start, time.time())
        return result

    async def afailed(self, error: BaseException) -> BaseException:
        self.failed(error)
        await cb.async_failure(self.router.callbacks, self.kwargs, error, self.start, time.time())
        return error


class _RouterBase:
    _is_async = False

    def __init__(
        self,
        model_list: Optional[Sequence[Mapping[str, Any]]] = None,
        *,
        config: Union[None, str, os.PathLike, Mapping[str, Any]] = None,
        routing_strategy: Optional[str] = None,
        num_retries: Optional[int] = None,
        timeout: Optional[float] = None,
        stream_timeout: Optional[float] = None,
        fallbacks: Optional[Mapping[str, Sequence[str]]] = None,
        context_window_fallbacks: Optional[Mapping[str, Sequence[str]]] = None,
        content_policy_fallbacks: Optional[Mapping[str, Sequence[str]]] = None,
        allowed_fails: Optional[int] = None,
        cooldown_time: Optional[float] = None,
        retry_backoff: Optional[float] = None,
        routing: Optional[Mapping[str, Any]] = None,
        redis_url: Optional[str] = None,
        callbacks: Optional[Sequence[Any]] = None,
        budget_manager: Any = None,
    ) -> None:
        r = _routing(routing_strategy, num_retries, timeout, stream_timeout, fallbacks, context_window_fallbacks,
                     content_policy_fallbacks, allowed_fails, cooldown_time, retry_backoff, routing)
        text = build_config(model_list, config=config, routing=r, redis_url=redis_url)
        core = _core()
        try:
            self._engine = core.Engine(text)
        except core.CoreError as e:
            raise error_from_core(e) from None
        self._callbacks = list(callbacks or [])
        self.budget_manager = budget_manager
        self.chat = _Chat(self)
        self.embeddings = _Embeddings(self)
        self.rerank = _Rerank(self)
        self.images = _Images(self)
        self.audio = _Audio(self)
        self.moderations = _Moderations(self)
        self.responses = _Responses(self)
        self.ocr = _Ocr(self)

    @property
    def callbacks(self) -> List[Any]:
        """This router's callbacks, then those set for the whole process."""
        return self._callbacks + cb.registered()

    def model_names(self) -> List[str]:
        """The model groups it routes to."""
        return list(self._engine.models())

    # A call: `run` on the engine, `cast` on its answer.
    def _run(self, call_type: str, body: Dict[str, Any], run: Callable[..., Any], cast: Callable[[Any], Any]) -> Any:
        raise NotImplementedError

    def _stream(self, body: Dict[str, Any]) -> Any:
        raise NotImplementedError


class Router(_RouterBase):
    """Routes calls to providers in this process: retries, fallbacks, cooldowns, load balancing
    and prices as the gateway has them. Every answer's ``response_meta`` says which deployment
    served it and what it cost."""

    def _run(self, call_type, body, run, cast):
        call = _Call(self, call_type, body)
        call.before()
        core = _core()
        try:
            out = run(self._engine, False)
        except core.CoreError as e:
            raise call.failed(error_from_core(e)) from None
        return call.succeeded(cast(out))

    def _stream(self, body):
        call = _Call(self, "completion", body)
        call.before()
        core = _core()
        try:
            s = self._engine.chat_stream(json.dumps(body))
        except core.CoreError as e:
            raise call.failed(error_from_core(e)) from None
        return RouterStream(s, call)


class AsyncRouter(_RouterBase):
    """:class:`Router` for asyncio: the same methods, each to be awaited."""

    _is_async = True

    async def _run(self, call_type, body, run, cast):
        call = _Call(self, call_type, body)
        call.before()
        core = _core()
        try:
            out = await run(self._engine, True)
        except core.CoreError as e:
            raise await call.afailed(error_from_core(e)) from None
        return await call.asucceeded(cast(out))

    async def _stream(self, body):
        call = _Call(self, "completion", body)
        call.before()
        core = _core()
        try:
            s = await self._engine.achat_stream(json.dumps(body))
        except core.CoreError as e:
            raise await call.afailed(error_from_core(e)) from None
        return AsyncRouterStream(s, call)


class RouterStream:
    """A streamed chat completion's chunks. ``response_meta`` (with the cost) is complete once the
    stream has been read to the end."""

    def __init__(self, core_stream: Any, call: _Call) -> None:
        self._s = core_stream
        self._call = call
        self.chunks: List[ChatCompletionChunk] = []

    @property
    def response_meta(self) -> ResponseMeta:
        return _meta(self._s.meta())

    def __iter__(self):
        core = _core()
        while True:
            try:
                raw = self._s.next()
            except core.CoreError as e:
                raise self._call.failed(error_from_core(e)) from None
            if raw is None:
                break
            chunk = ChatCompletionChunk.model_validate_json(raw)
            self.chunks.append(chunk)
            yield chunk
        self._finished()

    def _finished(self) -> None:
        from ._streaming import stream_chunk_builder

        if self.chunks:
            whole = stream_chunk_builder(self.chunks)
            whole._meta = self.response_meta
            self._call.succeeded(whole)

    def __enter__(self):
        return self

    def __exit__(self, *exc: Any) -> None:
        return None


class AsyncRouterStream(RouterStream):
    def __aiter__(self):
        return self._agen()

    async def _agen(self):
        core = _core()
        while True:
            try:
                raw = await self._s.anext()
            except StopAsyncIteration:
                break
            except core.CoreError as e:
                raise await self._call.afailed(error_from_core(e)) from None
            chunk = ChatCompletionChunk.model_validate_json(raw)
            self.chunks.append(chunk)
            yield chunk
        if self.chunks:
            from ._streaming import stream_chunk_builder

            whole = stream_chunk_builder(self.chunks)
            whole._meta = self.response_meta
            await self._call.asucceeded(whole)

    async def __aenter__(self):
        return self

    async def __aexit__(self, *exc: Any) -> None:
        return None


# --- Resources ------------------------------------------------------------------------------


def _json_call(method: str, cls: type) -> Callable[..., Any]:
    """A call to an engine method taking a JSON request and answering ``(json, meta)``."""

    def run_with(body: Dict[str, Any]) -> Tuple[Callable[..., Any], Callable[[Any], Any]]:
        text = json.dumps(body)

        def run(engine: Any, is_async: bool) -> Any:
            return getattr(engine, ("a" if is_async else "") + method)(text)

        def cast(out: Tuple[str, str]) -> Any:
            return _typed(cls, json.loads(out[0]), _meta(out[1]))

        return run, cast

    return run_with


def _forward_call(path: str, cls: Optional[type]) -> Callable[..., Any]:
    """A call forwarded to a model's deployments at ``path``, answering JSON (or bytes)."""

    def run_with(body: Dict[str, Any]) -> Tuple[Callable[..., Any], Callable[[Any], Any]]:
        text = json.dumps(body)
        model = body["model"]

        def run(engine: Any, is_async: bool) -> Any:
            return (engine.aforward if is_async else engine.forward)(model, path, text)

        def cast(out: Tuple[bytes, Optional[str], str]) -> Any:
            content, _, meta = out
            if cls is None:
                return bytes(content)
            return _typed(cls, json.loads(content), _meta(meta))

        return run, cast

    return run_with


class _Resource:
    def __init__(self, router: _RouterBase) -> None:
        self._r = router

    def _do(self, call_type: str, how: Callable[..., Any], body: Dict[str, Any]) -> Any:
        run, cast = how(body)
        return self._r._run(call_type, body, run, cast)


class _ChatCompletions(_Resource):
    def create(self, *, model: str, messages: Sequence[Mapping[str, Any]], stream: bool = False, **params: Any) -> Any:
        body = _body(dict(params, model=model, messages=list(messages)))
        if stream:
            body["stream"] = True
            return self._r._stream(body)
        return self._do("completion", _json_call("chat", ChatCompletion), body)


class _Chat(_Resource):
    def __init__(self, router: _RouterBase) -> None:
        super().__init__(router)
        self.completions = _ChatCompletions(router)


class _Embeddings(_Resource):
    def create(self, *, model: str, input: Any, **params: Any) -> Any:
        return self._do("embedding", _json_call("embed", EmbeddingResponse), _body(dict(params, model=model, input=input)))


class _Rerank(_Resource):
    def create(self, *, model: str, query: str, documents: Sequence[Any], **params: Any) -> Any:
        body = _body(dict(params, model=model, query=query, documents=list(documents)))
        return self._do("rerank", _json_call("rerank", RerankResponse), body)


class _Images(_Resource):
    def generate(self, *, model: str, prompt: str, **params: Any) -> Any:
        body = _body(dict(params, model=model, prompt=prompt))
        return self._do("image_generation", _forward_call("images/generations", ImagesResponse), body)


class _Speech(_Resource):
    def create(self, *, model: str, input: str, voice: str, **params: Any) -> Any:
        """Spoken audio, as bytes."""
        body = _body(dict(params, model=model, input=input, voice=voice))
        return self._do("speech", _forward_call("audio/speech", None), body)


class _Audio(_Resource):
    def __init__(self, router: _RouterBase) -> None:
        super().__init__(router)
        self.speech = _Speech(router)


class _Moderations(_Resource):
    def create(self, *, model: str, input: Any, **params: Any) -> Any:
        body = _body(dict(params, model=model, input=input))
        return self._do("moderation", _forward_call("moderations", ModerationResponse), body)


class _Responses(_Resource):
    def create(self, *, model: str, input: Any, **params: Any) -> Any:
        body = _body(dict(params, model=model, input=input))
        return self._do("responses", _forward_call("responses", Response), body)


class _Ocr(_Resource):
    def process(self, *, model: str, document: Union[str, Mapping[str, Any]], **params: Any) -> Any:
        if isinstance(document, str):
            document = {"type": "document_url", "document_url": document}
        body = _body(dict(params, model=model, document=dict(document)))
        return self._do("ocr", _forward_call("ocr", OcrResponse), body)
