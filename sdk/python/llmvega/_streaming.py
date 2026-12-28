"""Server-sent event streams, as iterators of typed chunks, and putting chunks back together."""

from __future__ import annotations

import json
from typing import Any, AsyncIterator, Callable, Dict, Iterable, Iterator, List, Optional

import httpx

from .types import ChatCompletion, ChatCompletionChunk, ResponseMeta

__all__ = ["Stream", "AsyncStream", "stream_chunk_builder"]


class _Event:
    __slots__ = ("event", "data")

    def __init__(self, event: Optional[str], data: str) -> None:
        self.event = event
        self.data = data


def _events(lines: Iterable[str]) -> Iterator[_Event]:
    event, data = None, []
    for line in lines:
        if line == "":
            if data:
                yield _Event(event, "\n".join(data))
            event, data = None, []
        elif line.startswith(":"):
            continue
        elif line.startswith("event:"):
            event = line[6:].strip()
        elif line.startswith("data:"):
            data.append(line[5:].lstrip(" "))
    if data:
        yield _Event(event, "\n".join(data))


def _parse(ev: _Event, cast: Callable[[Any], Any]) -> Any:
    from ._errors import APIError

    payload = json.loads(ev.data)
    if isinstance(payload, dict) and isinstance(payload.get("error"), dict) and ev.event != "message":
        raise APIError(str(payload["error"].get("message") or payload["error"]))
    return cast(payload)


class Stream:
    """The chunks of a streamed answer. Iterate it, or use it as a context manager so the
    connection is closed even when not read to the end."""

    def __init__(self, response: httpx.Response, cast: Callable[[Any], Any]) -> None:
        self.response = response
        self.response_meta = ResponseMeta.of(response.status_code, response.headers)
        self._cast = cast

    def __iter__(self) -> Iterator[Any]:
        try:
            for ev in _events(self.response.iter_lines()):
                if ev.data.strip() == "[DONE]":
                    break
                yield _parse(ev, self._cast)
        finally:
            self.response.close()

    def close(self) -> None:
        self.response.close()

    def __enter__(self) -> "Stream":
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()


class AsyncStream:
    """The chunks of a streamed answer, for ``async for``."""

    def __init__(self, response: httpx.Response, cast: Callable[[Any], Any]) -> None:
        self.response = response
        self.response_meta = ResponseMeta.of(response.status_code, response.headers)
        self._cast = cast

    async def __aiter__(self) -> AsyncIterator[Any]:
        try:
            lines: List[str] = []
            async for line in self.response.aiter_lines():
                lines.append(line)
                if line == "":
                    for ev in _events(lines):
                        if ev.data.strip() == "[DONE]":
                            return
                        yield _parse(ev, self._cast)
                    lines = []
            for ev in _events(lines):
                if ev.data.strip() == "[DONE]":
                    return
                yield _parse(ev, self._cast)
        finally:
            await self.response.aclose()

    async def close(self) -> None:
        await self.response.aclose()

    async def __aenter__(self) -> "AsyncStream":
        return self

    async def __aexit__(self, *exc: Any) -> None:
        await self.close()


def stream_chunk_builder(chunks: Iterable[ChatCompletionChunk]) -> ChatCompletion:
    """Puts a streamed chat completion's chunks back together as the completion they make:
    each choice's text and tool calls joined, its finish reason, and the usage reported last."""
    chunks = list(chunks)
    if not chunks:
        raise ValueError("there are no chunks to put together")
    choices: Dict[int, Dict[str, Any]] = {}
    usage = None
    for chunk in chunks:
        if chunk.usage is not None:
            usage = chunk.usage
        for c in chunk.choices:
            choice = choices.setdefault(
                c.index, {"role": "assistant", "content": [], "reasoning": [], "tools": {}, "finish": None}
            )
            d = c.delta
            if d.role:
                choice["role"] = d.role
            if d.content:
                choice["content"].append(d.content)
            if d.reasoning_content:
                choice["reasoning"].append(d.reasoning_content)
            for t in d.tool_calls or []:
                key = t.index if t.index is not None else len(choice["tools"])
                tool = choice["tools"].setdefault(key, {"id": None, "type": "function", "name": "", "arguments": []})
                if t.id:
                    tool["id"] = t.id
                if t.function is not None:
                    if t.function.name:
                        tool["name"] += t.function.name
                    if t.function.arguments:
                        tool["arguments"].append(t.function.arguments)
            if c.finish_reason:
                choice["finish"] = c.finish_reason
    first = chunks[0]
    built = []
    for index in sorted(choices):
        c = choices[index]
        message: Dict[str, Any] = {"role": c["role"], "content": "".join(c["content"]) or None}
        if c["reasoning"]:
            message["reasoning_content"] = "".join(c["reasoning"])
        if c["tools"]:
            message["tool_calls"] = [
                {"id": t["id"], "type": t["type"], "function": {"name": t["name"], "arguments": "".join(t["arguments"])}}
                for _, t in sorted(c["tools"].items())
            ]
        built.append({"index": index, "message": message, "finish_reason": c["finish"]})
    return ChatCompletion.model_validate(
        {
            "id": first.id,
            "object": "chat.completion",
            "created": first.created,
            "model": first.model,
            "choices": built,
            "usage": usage.model_dump() if usage is not None else None,
        }
    )
