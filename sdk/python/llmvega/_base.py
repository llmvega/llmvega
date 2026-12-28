"""The HTTP layer under both clients: requests described once, sent by a sync or an async
transport, with retries, errors mapped to their classes, and answers parsed into models.

Resources build a :class:`Req` and hand it to ``client._call``. The sync client answers the
value; the async client answers a coroutine of it. So one resource class serves both.
"""

from __future__ import annotations

import asyncio
import os
import random
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Dict, List, Mapping, Optional, Tuple, Type, TypeVar, Union

import httpx

from . import __version__ as _version
from ._errors import APIConnectionError, APIStatusError, APITimeoutError, BudgetExceededError, error_for
from ._streaming import AsyncStream, Stream
from .types import LvModel, Page, ResponseMeta

M = TypeVar("M", bound=LvModel)

DEFAULT_BASE_URL = "http://localhost:4000"
DEFAULT_TIMEOUT = 600.0
DEFAULT_MAX_RETRIES = 2
RETRY_STATUSES = frozenset({408, 409, 429, 500, 502, 503, 504})
MAX_BACKOFF = 8.0

#: A file to upload: a path, bytes, an open file, or ``(filename, content[, content_type])``.
FileInput = Union[str, os.PathLike, bytes, Any, Tuple[str, Any], Tuple[str, Any, str]]

Cast = Callable[[Any, ResponseMeta], Any]


@dataclass
class Req:
    method: str
    path: str
    json: Any = None
    params: Optional[Mapping[str, Any]] = None
    data: Optional[Dict[str, Any]] = None
    files: Optional[List[Tuple[str, Tuple[str, Any, Optional[str]]]]] = None
    headers: Dict[str, str] = field(default_factory=dict)
    stream: bool = False
    #: Answer the body's bytes instead of parsing it.
    raw: bool = False
    cast: Optional[Cast] = None
    timeout: Optional[float] = None


def model(cls: Type[M]) -> Cast:
    def cast(data: Any, meta: ResponseMeta) -> M:
        obj = cls.model_validate(data)
        obj._meta = meta
        return obj

    return cast


def page(cls: Type[LvModel]) -> Cast:
    def cast(data: Any, meta: ResponseMeta) -> Page:
        if isinstance(data, list):
            data = {"data": data}
        items = [cls.model_validate(d) for d in data.get("data", [])]
        out = Page.model_validate({**{k: v for k, v in data.items() if k != "data"}, "data": []})
        out.data = items
        out._meta = meta
        return out

    return cast


def chunk(cls: Type[LvModel]) -> Callable[[Any], Any]:
    return cls.model_validate


def plain(data: Any, meta: ResponseMeta) -> Any:
    return data


def clean(params: Mapping[str, Any]) -> Dict[str, Any]:
    """Parameters given, leaving out those left as ``None``."""
    return {k: v for k, v in params.items() if v is not None}


def file_part(value: FileInput, default_name: str = "file") -> Tuple[str, Any, Optional[str]]:
    """A file for a multipart upload, from whatever form it was given in."""
    if isinstance(value, tuple):
        name, content = value[0], value[1]
        content_type = value[2] if len(value) > 2 else None
        if isinstance(content, (str, os.PathLike)):
            content = Path(content).read_bytes()
        return (name, content, content_type)
    if isinstance(value, (str, os.PathLike)):
        p = Path(value)
        return (p.name, p.read_bytes(), None)
    if isinstance(value, (bytes, bytearray)):
        return (default_name, bytes(value), None)
    name = os.path.basename(getattr(value, "name", "") or default_name)
    return (name, value.read(), None)


def form_fields(params: Mapping[str, Any]) -> Dict[str, Any]:
    """Form fields as text, lists repeated as ``name[]``."""
    out: Dict[str, Any] = {}
    for k, v in clean(params).items():
        if isinstance(v, bool):
            out[k] = "true" if v else "false"
        elif isinstance(v, (list, tuple)):
            out[f"{k}[]"] = [str(x) for x in v]
        else:
            out[k] = str(v)
    return out


class BaseClient:
    _is_async = False

    def __init__(
        self,
        *,
        api_key: Optional[str],
        base_url: Optional[str],
        timeout: Optional[float],
        max_retries: Optional[int],
        default_headers: Optional[Mapping[str, str]],
    ) -> None:
        self.api_key = api_key if api_key is not None else os.environ.get("LLMVEGA_API_KEY")
        url = base_url or os.environ.get("LLMVEGA_BASE_URL") or DEFAULT_BASE_URL
        self.base_url = url.rstrip("/")
        self.timeout = DEFAULT_TIMEOUT if timeout is None else timeout
        self.max_retries = DEFAULT_MAX_RETRIES if max_retries is None else max_retries
        self.default_headers = dict(default_headers or {})

    def _headers(self, req: Req) -> Dict[str, str]:
        h = {"user-agent": f"llmvega-python/{_version}", "accept": "application/json"}
        if self.api_key:
            h["authorization"] = f"Bearer {self.api_key}"
        h.update(self.default_headers)
        h.update(req.headers)
        return h

    def _request_args(self, req: Req) -> Dict[str, Any]:
        args: Dict[str, Any] = {
            "method": req.method,
            "url": self.base_url + req.path,
            "headers": self._headers(req),
            "params": clean(req.params) if req.params else None,
            "timeout": req.timeout if req.timeout is not None else self.timeout,
        }
        if req.files is not None:
            args["files"] = req.files
            args["data"] = req.data or {}
        elif req.json is not None:
            args["json"] = req.json
        return args

    def _retry_delay(self, attempt: int, error: Optional[APIStatusError]) -> Optional[float]:
        """How long to wait before trying again, or ``None`` not to."""
        if attempt >= self.max_retries:
            return None
        if error is not None:
            if isinstance(error, BudgetExceededError) or error.status_code not in RETRY_STATUSES:
                return None
            if error.retry_after is not None and error.retry_after <= 60:
                return error.retry_after
        return min(MAX_BACKOFF, 0.5 * 2**attempt) * (0.75 + random.random() / 2)

    def _finish(self, req: Req, response: httpx.Response) -> Any:
        meta = ResponseMeta.of(response.status_code, response.headers)
        if req.raw:
            return response.content
        if response.status_code == 204 or not response.content:
            data: Any = {}
        else:
            data = response.json()
        return (req.cast or plain)(data, meta)


class SyncTransport(BaseClient):
    def __init__(self, *, http_client: Optional[httpx.Client] = None, **kw: Any) -> None:
        super().__init__(**kw)
        self._http = http_client or httpx.Client()
        self._owns_http = http_client is None

    def _call(self, req: Req) -> Any:
        attempt = 0
        while True:
            try:
                response = self._http.send(self._http.build_request(**self._request_args(req)), stream=req.stream)
            except httpx.TimeoutException as e:
                if (delay := self._retry_delay(attempt, None)) is None:
                    raise APITimeoutError(f"the gateway did not answer in time: {e}") from e
            except httpx.TransportError as e:
                if (delay := self._retry_delay(attempt, None)) is None:
                    raise APIConnectionError(f"cannot reach the gateway at {self.base_url}: {e}") from e
            else:
                if response.is_success:
                    if req.stream:
                        return Stream(response, req.cast)  # type: ignore[arg-type]
                    return self._finish(req, response)
                response.read()
                response.close()
                error = error_for(response)
                if (delay := self._retry_delay(attempt, error)) is None:
                    raise error
            time.sleep(delay)
            attempt += 1

    def close(self) -> None:
        if self._owns_http:
            self._http.close()

    def __enter__(self):
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()


class AsyncTransport(BaseClient):
    _is_async = True

    def __init__(self, *, http_client: Optional[httpx.AsyncClient] = None, **kw: Any) -> None:
        super().__init__(**kw)
        self._http = http_client or httpx.AsyncClient()
        self._owns_http = http_client is None

    async def _call(self, req: Req) -> Any:
        attempt = 0
        while True:
            try:
                response = await self._http.send(
                    self._http.build_request(**self._request_args(req)), stream=req.stream
                )
            except httpx.TimeoutException as e:
                if (delay := self._retry_delay(attempt, None)) is None:
                    raise APITimeoutError(f"the gateway did not answer in time: {e}") from e
            except httpx.TransportError as e:
                if (delay := self._retry_delay(attempt, None)) is None:
                    raise APIConnectionError(f"cannot reach the gateway at {self.base_url}: {e}") from e
            else:
                if response.is_success:
                    if req.stream:
                        return AsyncStream(response, req.cast)  # type: ignore[arg-type]
                    await response.aread()
                    return self._finish(req, response)
                await response.aread()
                await response.aclose()
                error = error_for(response)
                if (delay := self._retry_delay(attempt, error)) is None:
                    raise error
            await asyncio.sleep(delay)
            attempt += 1

    async def close(self) -> None:
        if self._owns_http:
            await self._http.aclose()

    async def __aenter__(self):
        return self

    async def __aexit__(self, *exc: Any) -> None:
        await self.close()
