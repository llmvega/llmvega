"""Providers of your own: a :class:`CustomLLM` answers chat, embedding and image requests in
OpenAI's format however you like.

In this process, register it under a provider name and call it like any other provider:

    class Echo(llmvega.CustomLLM):
        def completion(self, request):
            text = request["messages"][-1]["content"]
            return {"choices": [{"message": {"role": "assistant", "content": text}}]}

    llmvega.custom_provider_map.append({"provider": "echo", "custom_handler": Echo()})
    reply = llmvega.completion(model="echo/any", messages=[{"role": "user", "content": "Hi"}])

For the gateway, or a :class:`~llmvega.Router`, serve it over HTTP and give the deployment
provider ``custom_llm`` with ``api_base`` at its address (and ``api_key`` when it has one):

    llmvega.custom.serve(Echo(), port=8100, api_key="a-shared-secret")

It then answers OpenAI's ``/v1/chat/completions`` (streamed too), ``/v1/embeddings`` and
``/v1/images/generations``, with Python's own HTTP server.

A handler fills in only what it has: an answer with no ``id``, ``object``, ``created``, ``model``
or ``finish_reason`` gets them. To refuse a request with a status of your choosing, raise
:class:`CustomLLMError`.
"""

from __future__ import annotations

import asyncio
import hmac
import json
import logging
import socket
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, AsyncIterator, Dict, Iterator, List, Mapping, Optional, Tuple

log = logging.getLogger("llmvega.custom")

__all__ = ["CustomLLM", "CustomLLMError", "custom_provider_map", "handler_for", "serve"]

#: ``{"provider": name, "custom_handler": CustomLLM}`` entries, consulted by ``llmvega.completion``,
#: ``embedding`` and ``image_generation`` (and their async forms) for ``<name>/<model>``.
custom_provider_map: List[Dict[str, Any]] = []


class CustomLLMError(Exception):
    """A refusal, answered with ``status_code`` and an OpenAI-format error."""

    def __init__(self, status_code: int, message: str, type: str = "invalid_request_error") -> None:
        super().__init__(message)
        self.status_code = status_code
        self.message = message
        self.type = type


class CustomLLM:
    """Override the calls you serve. Each takes the request as a dict in OpenAI's format and
    answers a dict in OpenAI's format; ``model`` is the name after the provider. The async forms
    run the sync ones in a thread unless overridden, and a stream is one chunk of the whole answer
    unless :meth:`streaming` is overridden."""

    def completion(self, request: Dict[str, Any]) -> Dict[str, Any]:
        raise CustomLLMError(400, "this provider does not serve chat completions")

    def streaming(self, request: Dict[str, Any]) -> Iterator[Dict[str, Any]]:
        whole = _chat_completion(self.completion(request), request)
        yield from _as_chunks(whole)

    def embedding(self, request: Dict[str, Any]) -> Dict[str, Any]:
        raise CustomLLMError(400, "this provider does not serve embeddings")

    def image_generation(self, request: Dict[str, Any]) -> Dict[str, Any]:
        raise CustomLLMError(400, "this provider does not serve images")

    async def acompletion(self, request: Dict[str, Any]) -> Dict[str, Any]:
        return await asyncio.to_thread(self.completion, request)

    async def astreaming(self, request: Dict[str, Any]) -> AsyncIterator[Dict[str, Any]]:
        chunks = await asyncio.to_thread(lambda: list(self.streaming(request)))
        for c in chunks:
            yield c

    async def aembedding(self, request: Dict[str, Any]) -> Dict[str, Any]:
        return await asyncio.to_thread(self.embedding, request)

    async def aimage_generation(self, request: Dict[str, Any]) -> Dict[str, Any]:
        return await asyncio.to_thread(self.image_generation, request)


def handler_for(model: str) -> Optional[Tuple[CustomLLM, str]]:
    """The registered handler for ``<provider>/<model>``, and the model name after the provider."""
    provider, sep, rest = model.partition("/")
    if not sep:
        return None
    for entry in reversed(custom_provider_map):
        if entry.get("provider") == provider:
            handler = entry.get("custom_handler")
            if not isinstance(handler, CustomLLM):
                raise TypeError(f"custom provider `{provider}`: custom_handler must be a llmvega.CustomLLM")
            return handler, rest
    return None


# --- Filling in answers --------------------------------------------------------------------------


def _chat_completion(answer: Mapping[str, Any], request: Mapping[str, Any]) -> Dict[str, Any]:
    out = dict(answer)
    out.setdefault("id", "chatcmpl-" + uuid.uuid4().hex)
    out["object"] = "chat.completion"
    out.setdefault("created", int(time.time()))
    out.setdefault("model", request.get("model"))
    choices = []
    for i, c in enumerate(out.get("choices") or []):
        c = dict(c)
        c.setdefault("index", i)
        message = dict(c.get("message") or {})
        message.setdefault("role", "assistant")
        c["message"] = message
        c.setdefault("finish_reason", "tool_calls" if message.get("tool_calls") else "stop")
        choices.append(c)
    out["choices"] = choices
    return out


def _chunk(chunk: Mapping[str, Any], request: Mapping[str, Any], cid: str, created: int) -> Dict[str, Any]:
    out = dict(chunk)
    out.setdefault("id", cid)
    out["object"] = "chat.completion.chunk"
    out.setdefault("created", created)
    out.setdefault("model", request.get("model"))
    choices = []
    for i, c in enumerate(out.get("choices") or []):
        c = dict(c)
        c.setdefault("index", i)
        c.setdefault("delta", {})
        c.setdefault("finish_reason", None)
        choices.append(c)
    out["choices"] = choices
    return out


def _as_chunks(whole: Mapping[str, Any]) -> Iterator[Dict[str, Any]]:
    """A whole answer as a stream: its content, then its end and usage."""
    choices = whole.get("choices") or []
    yield {
        "id": whole["id"], "created": whole["created"], "model": whole.get("model"),
        "choices": [{"index": c["index"], "delta": c["message"]} for c in choices],
    }
    last: Dict[str, Any] = {
        "id": whole["id"], "created": whole["created"], "model": whole.get("model"),
        "choices": [{"index": c["index"], "delta": {}, "finish_reason": c["finish_reason"]} for c in choices],
    }
    if whole.get("usage"):
        last["usage"] = whole["usage"]
    yield last


def _embeddings(answer: Mapping[str, Any], request: Mapping[str, Any]) -> Dict[str, Any]:
    out = dict(answer)
    out["object"] = "list"
    out.setdefault("model", request.get("model"))
    out["data"] = [dict({"object": "embedding", "index": i}, **d) for i, d in enumerate(out.get("data") or [])]
    out.setdefault("usage", {"prompt_tokens": 0, "total_tokens": 0})
    return out


def _images(answer: Mapping[str, Any]) -> Dict[str, Any]:
    out = dict(answer)
    out.setdefault("created", int(time.time()))
    return out


# --- In this process -------------------------------------------------------------------------------


def _request(model: str, params: Mapping[str, Any]) -> Dict[str, Any]:
    body = {k: v for k, v in params.items() if v is not None and k != "extra_body"}
    body.update(params.get("extra_body") or {})
    body["model"] = model
    return body


def _meta(model: str) -> Any:
    from .types import ResponseMeta

    return ResponseMeta(model_group=model, deployment_id=None, attempts=1, fallbacks=[], cost=None)


def _typed(cls: type, body: Any, model: str) -> Any:
    obj = cls.model_validate(body)
    obj._meta = _meta(model)
    return obj


class _Hooks:
    """The process's callbacks around one in-process call, as a router has them."""

    def __init__(self, call_type: str, model: str, body: Mapping[str, Any]) -> None:
        from . import hooks

        self.cb = hooks
        self.loggers = hooks.registered()
        self.kwargs = {"call_type": call_type, **body, "model": model}
        self.start = time.time()
        hooks.pre_call(self.loggers, self.kwargs)

    def ok(self, result: Any) -> Any:
        self.cb.success(self.loggers, self.kwargs, result, self.start, time.time())
        return result

    def failed(self, error: BaseException) -> None:
        self.cb.failure(self.loggers, self.kwargs, error, self.start, time.time())

    async def aok(self, result: Any) -> Any:
        self.ok(result)
        await self.cb.async_success(self.loggers, self.kwargs, result, self.start, time.time())
        return result

    async def afailed(self, error: BaseException) -> None:
        self.failed(error)
        await self.cb.async_failure(self.loggers, self.kwargs, error, self.start, time.time())


_KINDS = {
    "completion": ("completion", "ChatCompletion", _chat_completion),
    "embedding": ("embedding", "EmbeddingResponse", lambda a, r: _embeddings(a, r)),
    "image_generation": ("image_generation", "ImagesResponse", lambda a, r: _images(a)),
}


def call(kind: str, model: str, params: Mapping[str, Any]) -> Any:
    """``kind`` (completion, embedding or image_generation) on the registered handler for ``model``."""
    from . import types

    handler, name = handler_for(model)  # type: ignore[misc]
    request = _request(name, params)
    if kind == "completion" and request.get("stream"):
        return _Stream(handler, model, request)
    method, cls, fill = _KINDS[kind]
    hooks = _Hooks(kind, model, request)
    try:
        answer = fill(getattr(handler, method)(request), request)
    except BaseException as e:
        hooks.failed(e)
        raise
    return hooks.ok(_typed(getattr(types, cls), answer, model))


async def acall(kind: str, model: str, params: Mapping[str, Any]) -> Any:
    from . import types

    handler, name = handler_for(model)  # type: ignore[misc]
    request = _request(name, params)
    if kind == "completion" and request.get("stream"):
        return _AsyncStream(handler, model, request)
    method, cls, fill = _KINDS[kind]
    hooks = _Hooks(kind, model, request)
    try:
        answer = fill(await getattr(handler, "a" + method)(request), request)
    except BaseException as e:
        await hooks.afailed(e)
        raise
    return await hooks.aok(_typed(getattr(types, cls), answer, model))


class _Stream:
    """A handler's streamed answer as typed chunks; callbacks see the whole answer at the end."""

    def __init__(self, handler: CustomLLM, model: str, request: Dict[str, Any]) -> None:
        self._handler, self._model, self._request = handler, model, request
        self.chunks: List[Any] = []
        self._id, self._created = "chatcmpl-" + uuid.uuid4().hex, int(time.time())

    @property
    def response_meta(self) -> Any:
        return _meta(self._model)

    def _typed_chunk(self, raw: Mapping[str, Any]) -> Any:
        from .types import ChatCompletionChunk

        chunk = ChatCompletionChunk.model_validate(_chunk(raw, self._request, self._id, self._created))
        self.chunks.append(chunk)
        return chunk

    def _whole(self) -> Any:
        from ._streaming import stream_chunk_builder

        whole = stream_chunk_builder(self.chunks)
        whole._meta = self.response_meta
        return whole

    def __iter__(self) -> Iterator[Any]:
        hooks = _Hooks("completion", self._model, self._request)
        try:
            for raw in self._handler.streaming(self._request):
                yield self._typed_chunk(raw)
        except BaseException as e:
            hooks.failed(e)
            raise
        if self.chunks:
            hooks.ok(self._whole())

    def __enter__(self) -> "_Stream":
        return self

    def __exit__(self, *exc: Any) -> None:
        return None


class _AsyncStream(_Stream):
    def __aiter__(self) -> AsyncIterator[Any]:
        return self._agen()

    async def _agen(self) -> AsyncIterator[Any]:
        hooks = _Hooks("completion", self._model, self._request)
        try:
            async for raw in self._handler.astreaming(self._request):
                yield self._typed_chunk(raw)
        except BaseException as e:
            await hooks.afailed(e)
            raise
        if self.chunks:
            await hooks.aok(self._whole())

    async def __aenter__(self) -> "_AsyncStream":
        return self

    async def __aexit__(self, *exc: Any) -> None:
        return None


# --- Over HTTP -------------------------------------------------------------------------------------

_MAX_BODY = 32 << 20


def _error_body(message: str, type: str) -> bytes:
    return json.dumps({"error": {"message": message, "type": type, "code": None}}).encode()


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "llmvega-custom-llm"
    llm: CustomLLM
    api_key: Optional[str]

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002 - the base class's name
        log.debug("%s " + format, self.address_string(), *args)

    def _send(self, status: int, body: bytes, content_type: str = "application/json") -> None:
        self.send_response(status)
        self.send_header("content-type", content_type)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _fail(self, status: int, message: str, type: str = "invalid_request_error") -> None:
        self._send(status, _error_body(message, type))

    def do_GET(self) -> None:  # noqa: N802
        if self.path.rstrip("/") in ("/health", "/v1/health"):
            self._send(200, b'{"status":"ok"}')
        else:
            self._fail(404, f"no route {self.path}")

    def do_POST(self) -> None:  # noqa: N802
        path = self.path.split("?", 1)[0].rstrip("/")
        if path.startswith("/v1/"):
            path = path[3:]
        route = {"/chat/completions": "completion", "/embeddings": "embedding",
                 "/images/generations": "image_generation"}.get(path)
        if route is None:
            return self._fail(404, f"no route {self.path}")
        if self.api_key is not None:
            given = self.headers.get("authorization", "")
            if not hmac.compare_digest(given.encode(), f"Bearer {self.api_key}".encode()):
                return self._fail(401, "the API key is missing or wrong", "authentication_error")
        try:
            length = int(self.headers.get("content-length") or 0)
        except ValueError:
            return self._fail(400, "content-length is not a number")
        if length > _MAX_BODY:
            return self._fail(413, "the request is too large")
        try:
            request = json.loads(self.rfile.read(length) or b"{}")
            if not isinstance(request, dict):
                raise ValueError("not an object")
        except ValueError:
            return self._fail(400, "the body is not a JSON object")
        try:
            if route == "completion" and request.get("stream"):
                return self._stream(request)
            if route == "completion":
                answer = _chat_completion(self.llm.completion(request), request)
            elif route == "embedding":
                answer = _embeddings(self.llm.embedding(request), request)
            else:
                answer = _images(self.llm.image_generation(request))
        except CustomLLMError as e:
            return self._fail(e.status_code, e.message, e.type)
        except Exception:  # noqa: BLE001 - reported to the caller without its details
            log.exception("custom handler failed on %s", path)
            return self._fail(500, "the custom handler failed", "server_error")
        self._send(200, json.dumps(answer).encode())

    def _stream(self, request: Dict[str, Any]) -> None:
        chunks = iter(self.llm.streaming(request))
        cid, created = "chatcmpl-" + uuid.uuid4().hex, int(time.time())
        try:
            first = next(chunks, None)
        except CustomLLMError as e:
            return self._fail(e.status_code, e.message, e.type)
        except Exception:  # noqa: BLE001
            log.exception("custom handler failed on a stream")
            return self._fail(500, "the custom handler failed", "server_error")
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("cache-control", "no-cache")
        self.send_header("transfer-encoding", "chunked")
        self.end_headers()

        def write(data: bytes) -> None:
            self.wfile.write(b"%x\r\n%s\r\n" % (len(data), data))
            self.wfile.flush()

        try:
            raw = first
            while raw is not None:
                write(b"data: " + json.dumps(_chunk(raw, request, cid, created)).encode() + b"\n\n")
                raw = next(chunks, None)
            write(b"data: [DONE]\n\n")
        except Exception:  # noqa: BLE001 - once begun, a failure can only end the stream
            log.exception("custom handler failed during a stream")
            write(b"data: " + _error_body("the custom handler failed", "server_error") + b"\n\n")
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()


class _Server(ThreadingHTTPServer):
    """Closing it also closes the connections clients keep open for their next request, so no thread
    is left waiting on one when the program ends; a connection that breaks is logged, not printed."""

    daemon_threads = True

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        super().__init__(*args, **kwargs)
        self._open: set = set()
        self._open_lock = threading.Lock()

    def process_request(self, request: Any, client_address: Any) -> None:
        with self._open_lock:
            self._open.add(request)
        super().process_request(request, client_address)

    def shutdown_request(self, request: Any) -> None:
        with self._open_lock:
            self._open.discard(request)
        super().shutdown_request(request)

    def server_close(self) -> None:
        super().server_close()
        with self._open_lock:
            still_open = list(self._open)
        for conn in still_open:
            try:
                conn.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def handle_error(self, request: Any, client_address: Any) -> None:
        log.debug("a request from %s failed", client_address, exc_info=True)


def serve(llm: CustomLLM, host: str = "127.0.0.1", port: int = 8100, *, api_key: Optional[str] = None,
          background: bool = False) -> ThreadingHTTPServer:
    """Serves ``llm`` over HTTP in OpenAI's format. With ``api_key``, a request must carry
    ``Authorization: Bearer <api_key>``. Blocks until stopped, unless ``background``, which runs it
    on a thread and returns at once (``server.shutdown()`` then ``server.server_close()`` stop it;
    ``server.server_address`` is where it listens, which tells the port when 0 was asked)."""
    if not isinstance(llm, CustomLLM):
        raise TypeError("serve takes a llmvega.CustomLLM")
    handler = type("CustomLLMHandler", (_Handler,), {"llm": llm, "api_key": api_key})
    server = _Server((host, port), handler)
    if background:
        threading.Thread(target=server.serve_forever, name="llmvega-custom-llm", daemon=True).start()
    else:
        try:
            server.serve_forever()
        finally:
            server.server_close()
    return server
