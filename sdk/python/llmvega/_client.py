"""The clients: :class:`Client` for plain calls and :class:`AsyncClient` for ``await``."""

from __future__ import annotations

from typing import Any, Mapping, Optional

import httpx

from . import _resources as r
from ._base import AsyncTransport, SyncTransport
from .admin import Admin


class _Surface:
    def _mount(self) -> None:
        self.chat = r.Chat(self)
        self.completions = r.Completions(self)
        self.embeddings = r.Embeddings(self)
        self.images = r.Images(self)
        self.audio = r.Audio(self)
        self.moderations = r.Moderations(self)
        self.rerank = r.Rerank(self)
        self.responses = r.Responses(self)
        self.messages = r.Messages(self)
        self.models = r.Models(self)
        self.files = r.Files(self)
        self.batches = r.Batches(self)
        self.vector_stores = r.VectorStores(self)
        self.rag = r.Rag(self)
        self.search = r.Search(self)
        self.ocr = r.Ocr(self)
        self.videos = r.Videos(self)
        self.admin = Admin(self)


class Client(SyncTransport, _Surface):
    """A client of a LLMVega gateway.

    ``api_key`` and ``base_url`` default to ``LLMVEGA_API_KEY`` and ``LLMVEGA_BASE_URL``.
    Calls that fail for a reason worth retrying (a rate limit, a timeout, an unavailable
    provider) are tried again up to ``max_retries`` times, waiting as the gateway asks; a spent
    budget is not. Pass ``http_client`` for your own proxies, TLS settings or connection pool.
    """

    def __init__(
        self,
        *,
        api_key: Optional[str] = None,
        base_url: Optional[str] = None,
        timeout: Optional[float] = None,
        max_retries: Optional[int] = None,
        default_headers: Optional[Mapping[str, str]] = None,
        http_client: Optional[httpx.Client] = None,
    ) -> None:
        super().__init__(
            api_key=api_key,
            base_url=base_url,
            timeout=timeout,
            max_retries=max_retries,
            default_headers=default_headers,
            http_client=http_client,
        )
        self._mount()

    def with_options(self, **options: Any) -> "Client":
        """A client like this one with some options changed, sharing its connections."""
        kw = dict(api_key=self.api_key, base_url=self.base_url, timeout=self.timeout,
                  max_retries=self.max_retries, default_headers=self.default_headers, http_client=self._http)
        kw.update(options)
        return Client(**kw)


class AsyncClient(AsyncTransport, _Surface):
    """:class:`Client` for asyncio: the same methods, each to be awaited; streams are iterated
    with ``async for``."""

    def __init__(
        self,
        *,
        api_key: Optional[str] = None,
        base_url: Optional[str] = None,
        timeout: Optional[float] = None,
        max_retries: Optional[int] = None,
        default_headers: Optional[Mapping[str, str]] = None,
        http_client: Optional[httpx.AsyncClient] = None,
    ) -> None:
        super().__init__(
            api_key=api_key,
            base_url=base_url,
            timeout=timeout,
            max_retries=max_retries,
            default_headers=default_headers,
            http_client=http_client,
        )
        self._mount()

    def with_options(self, **options: Any) -> "AsyncClient":
        kw = dict(api_key=self.api_key, base_url=self.base_url, timeout=self.timeout,
                  max_retries=self.max_retries, default_headers=self.default_headers, http_client=self._http)
        kw.update(options)
        return AsyncClient(**kw)
