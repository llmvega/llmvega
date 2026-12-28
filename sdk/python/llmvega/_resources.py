"""The gateway's inference API, in the shape of OpenAI's Python SDK where one exists.

Each method takes the API's own parameters as keywords; any the SDK does not name pass through
in ``extra_body``. Routing hints go in ``tags``, ``priority`` and ``timeout`` and are sent as
the gateway's headers.
"""

from __future__ import annotations

import asyncio
import time
from typing import Any, Dict, List, Mapping, Optional, Sequence, Union

from ._base import FileInput, Req, chunk, clean, file_part, form_fields, page, plain
from ._base import model as as_model
from .types import (
    Batch,
    ChatCompletion,
    ChatCompletionChunk,
    Completion,
    Deleted,
    EmbeddingResponse,
    FileObject,
    ImagesResponse,
    Message,
    Model,
    ModerationResponse,
    OcrResponse,
    RerankResponse,
    Response,
    SearchResponse,
    SearchTool,
    Transcription,
    VectorStore,
    VectorStoreFile,
    VectorStoreSearchResult,
    Video,
)

_NOT_SENT = ("extra_body", "extra_headers", "tags", "priority", "timeout")


class Resource:
    def __init__(self, client: Any) -> None:
        self._c = client

    def _call(self, req: Req) -> Any:
        return self._c._call(req)


def _routing(params: Dict[str, Any]) -> Dict[str, str]:
    """The gateway's routing headers, from ``tags``, ``priority`` and ``timeout``."""
    h: Dict[str, str] = dict(params.get("extra_headers") or {})
    if params.get("tags"):
        h["x-llmvega-tags"] = ",".join(params["tags"])
    if params.get("priority") is not None:
        h["x-llmvega-priority"] = str(params["priority"])
    if params.get("timeout") is not None:
        h["x-llmvega-timeout"] = str(params["timeout"])
    return h


def _body(params: Dict[str, Any]) -> Dict[str, Any]:
    body = {k: v for k, v in params.items() if v is not None and k not in _NOT_SENT}
    body.update(params.get("extra_body") or {})
    return body


def _post(path: str, params: Dict[str, Any], cast: Any, **kw: Any) -> Req:
    timeout = params.get("timeout")
    return Req("POST", path, json=_body(params), headers=_routing(params), cast=cast,
               timeout=timeout + 5 if timeout is not None else None, **kw)


# --- Chat and text --------------------------------------------------------------------------


class ChatCompletions(Resource):
    def create(self, *, model: str, messages: Sequence[Mapping[str, Any]], stream: bool = False, **params: Any) -> Any:
        """A chat completion; with ``stream=True``, a stream of :class:`ChatCompletionChunk`."""
        body = dict(params, model=model, messages=list(messages))
        if stream:
            body["stream"] = True
            return self._call(_post("/v1/chat/completions", body, chunk(ChatCompletionChunk), stream=True))
        return self._call(_post("/v1/chat/completions", body, as_model(ChatCompletion)))


class Chat(Resource):
    def __init__(self, client: Any) -> None:
        super().__init__(client)
        self.completions = ChatCompletions(client)


class Completions(Resource):
    def create(self, *, model: str, prompt: Any, stream: bool = False, **params: Any) -> Any:
        body = dict(params, model=model, prompt=prompt)
        if stream:
            body["stream"] = True
            return self._call(_post("/v1/completions", body, chunk(Completion), stream=True))
        return self._call(_post("/v1/completions", body, as_model(Completion)))


class Embeddings(Resource):
    def create(self, *, model: str, input: Any, **params: Any) -> Any:
        return self._call(_post("/v1/embeddings", dict(params, model=model, input=input), as_model(EmbeddingResponse)))


class Moderations(Resource):
    def create(self, *, input: Any, model: Optional[str] = None, **params: Any) -> Any:
        return self._call(_post("/v1/moderations", dict(params, input=input, model=model), as_model(ModerationResponse)))


class Rerank(Resource):
    def create(self, *, model: str, query: str, documents: Sequence[Any], top_n: Optional[int] = None, **params: Any) -> Any:
        body = dict(params, model=model, query=query, documents=list(documents), top_n=top_n)
        return self._call(_post("/v1/rerank", body, as_model(RerankResponse)))


class Responses(Resource):
    def create(self, *, model: str, input: Any, stream: bool = False, **params: Any) -> Any:
        """A Responses API response; with ``stream=True``, its events as dicts."""
        body = dict(params, model=model, input=input)
        if stream:
            body["stream"] = True
            return self._call(_post("/v1/responses", body, dict, stream=True))
        return self._call(_post("/v1/responses", body, as_model(Response)))

    def retrieve(self, response_id: str) -> Any:
        return self._call(Req("GET", f"/v1/responses/{response_id}", cast=as_model(Response)))

    def delete(self, response_id: str) -> Any:
        return self._call(Req("DELETE", f"/v1/responses/{response_id}", cast=as_model(Deleted)))

    def cancel(self, response_id: str) -> Any:
        return self._call(Req("POST", f"/v1/responses/{response_id}/cancel", cast=as_model(Response)))

    def input_items(self, response_id: str, **params: Any) -> Any:
        return self._call(Req("GET", f"/v1/responses/{response_id}/input_items", params=params, cast=plain))


class Messages(Resource):
    """Anthropic's Messages API, on any model the gateway has."""

    def create(self, *, model: str, messages: Sequence[Mapping[str, Any]], max_tokens: int,
               stream: bool = False, **params: Any) -> Any:
        body = dict(params, model=model, messages=list(messages), max_tokens=max_tokens)
        headers = {"anthropic-version": "2023-06-01"}
        if stream:
            body["stream"] = True
            req = _post("/v1/messages", body, dict, stream=True)
        else:
            req = _post("/v1/messages", body, as_model(Message))
        req.headers.update(headers)
        return self._call(req)

    def count_tokens(self, *, model: str, messages: Sequence[Mapping[str, Any]], **params: Any) -> Any:
        req = _post("/v1/messages/count_tokens", dict(params, model=model, messages=list(messages)), plain)
        req.headers["anthropic-version"] = "2023-06-01"
        return self._call(req)


class Models(Resource):
    def list(self) -> Any:
        """The models this key may use."""
        return self._call(Req("GET", "/v1/models", cast=page(Model)))


# --- Images and audio -----------------------------------------------------------------------


class Images(Resource):
    def generate(self, *, model: str, prompt: str, **params: Any) -> Any:
        return self._call(_post("/v1/images/generations", dict(params, model=model, prompt=prompt), as_model(ImagesResponse)))

    def edit(self, *, model: str, image: FileInput, prompt: str, mask: Optional[FileInput] = None, **params: Any) -> Any:
        files = [("image", file_part(image, "image.png"))]
        if mask is not None:
            files.append(("mask", file_part(mask, "mask.png")))
        data = form_fields(dict(_body(params), model=model, prompt=prompt))
        return self._call(Req("POST", "/v1/images/edits", data=data, files=files, headers=_routing(params),
                              cast=as_model(ImagesResponse)))


class Speech(Resource):
    def create(self, *, model: str, input: str, voice: str, **params: Any) -> Any:
        """Spoken audio, as bytes."""
        req = _post("/v1/audio/speech", dict(params, model=model, input=input, voice=voice), None)
        req.raw = True
        return self._call(req)


class _AudioText(Resource):
    _path = ""

    def create(self, *, model: str, file: FileInput, **params: Any) -> Any:
        data = form_fields(dict(_body(params), model=model))
        files = [("file", file_part(file, "audio.mp3"))]
        fmt = params.get("response_format")
        cast = as_model(Transcription) if fmt in (None, "json", "verbose_json") else None
        req = Req("POST", self._path, data=data, files=files, headers=_routing(params), cast=cast, raw=cast is None)
        return self._call(req)


class Transcriptions(_AudioText):
    _path = "/v1/audio/transcriptions"


class Translations(_AudioText):
    _path = "/v1/audio/translations"


class Audio(Resource):
    def __init__(self, client: Any) -> None:
        super().__init__(client)
        self.speech = Speech(client)
        self.transcriptions = Transcriptions(client)
        self.translations = Translations(client)


# --- Files and batches ----------------------------------------------------------------------


class Files(Resource):
    def create(self, *, file: FileInput, purpose: str) -> Any:
        return self._call(Req("POST", "/v1/files", data={"purpose": purpose}, files=[("file", file_part(file))],
                              cast=as_model(FileObject)))

    def list(self, *, purpose: Optional[str] = None, after: Optional[str] = None, limit: Optional[int] = None) -> Any:
        return self._call(Req("GET", "/v1/files", params={"purpose": purpose, "after": after, "limit": limit},
                              cast=page(FileObject)))

    def retrieve(self, file_id: str) -> Any:
        return self._call(Req("GET", f"/v1/files/{file_id}", cast=as_model(FileObject)))

    def content(self, file_id: str) -> Any:
        """The file's bytes."""
        return self._call(Req("GET", f"/v1/files/{file_id}/content", raw=True))

    def delete(self, file_id: str) -> Any:
        return self._call(Req("DELETE", f"/v1/files/{file_id}", cast=as_model(Deleted)))


class Batches(Resource):
    def create(self, *, input_file_id: str, endpoint: str, completion_window: str = "24h",
               metadata: Optional[Mapping[str, str]] = None) -> Any:
        body = clean({"input_file_id": input_file_id, "endpoint": endpoint,
                      "completion_window": completion_window, "metadata": metadata})
        return self._call(Req("POST", "/v1/batches", json=body, cast=as_model(Batch)))

    def retrieve(self, batch_id: str) -> Any:
        return self._call(Req("GET", f"/v1/batches/{batch_id}", cast=as_model(Batch)))

    def list(self, *, after: Optional[str] = None, limit: Optional[int] = None) -> Any:
        return self._call(Req("GET", "/v1/batches", params={"after": after, "limit": limit}, cast=page(Batch)))

    def cancel(self, batch_id: str) -> Any:
        return self._call(Req("POST", f"/v1/batches/{batch_id}/cancel", cast=as_model(Batch)))


# --- Vector stores and retrieval ------------------------------------------------------------


class VectorStoreFiles(Resource):
    def create(self, vector_store_id: str, *, file_id: str, attributes: Optional[Mapping[str, Any]] = None,
               chunking_strategy: Optional[Mapping[str, Any]] = None) -> Any:
        body = clean({"file_id": file_id, "attributes": attributes, "chunking_strategy": chunking_strategy})
        return self._call(Req("POST", f"/v1/vector_stores/{vector_store_id}/files", json=body,
                              cast=as_model(VectorStoreFile)))

    def list(self, vector_store_id: str, **params: Any) -> Any:
        return self._call(Req("GET", f"/v1/vector_stores/{vector_store_id}/files", params=params,
                              cast=page(VectorStoreFile)))

    def retrieve(self, vector_store_id: str, file_id: str) -> Any:
        return self._call(Req("GET", f"/v1/vector_stores/{vector_store_id}/files/{file_id}",
                              cast=as_model(VectorStoreFile)))

    def content(self, vector_store_id: str, file_id: str) -> Any:
        return self._call(Req("GET", f"/v1/vector_stores/{vector_store_id}/files/{file_id}/content", cast=plain))

    def delete(self, vector_store_id: str, file_id: str) -> Any:
        return self._call(Req("DELETE", f"/v1/vector_stores/{vector_store_id}/files/{file_id}", cast=as_model(Deleted)))

    def poll(self, vector_store_id: str, file_id: str, *, interval: float = 1.0, max_wait: float = 600.0) -> Any:
        """Looks at a file being added until it is no longer ``in_progress``, and answers it."""
        if self._c._is_async:
            return self._apoll(vector_store_id, file_id, interval, max_wait)
        deadline = time.monotonic() + max_wait
        while True:
            f = self.retrieve(vector_store_id, file_id)
            if f.status != "in_progress" or time.monotonic() >= deadline:
                return f
            time.sleep(interval)

    async def _apoll(self, vector_store_id: str, file_id: str, interval: float, max_wait: float) -> Any:
        deadline = time.monotonic() + max_wait
        while True:
            f = await self.retrieve(vector_store_id, file_id)
            if f.status != "in_progress" or time.monotonic() >= deadline:
                return f
            await asyncio.sleep(interval)

    def create_and_poll(self, vector_store_id: str, *, file_id: str, interval: float = 1.0,
                        max_wait: float = 600.0, **params: Any) -> Any:
        """Adds a file and waits until it has been read and embedded (or has failed)."""
        if self._c._is_async:
            async def run() -> Any:
                await self.create(vector_store_id, file_id=file_id, **params)
                return await self._apoll(vector_store_id, file_id, interval, max_wait)

            return run()
        self.create(vector_store_id, file_id=file_id, **params)
        return self.poll(vector_store_id, file_id, interval=interval, max_wait=max_wait)


class VectorStores(Resource):
    def __init__(self, client: Any) -> None:
        super().__init__(client)
        self.files = VectorStoreFiles(client)

    def create(self, *, name: Optional[str] = None, file_ids: Optional[List[str]] = None, **params: Any) -> Any:
        body = clean(dict(params, name=name, file_ids=file_ids))
        return self._call(Req("POST", "/v1/vector_stores", json=body, cast=as_model(VectorStore)))

    def list(self, **params: Any) -> Any:
        return self._call(Req("GET", "/v1/vector_stores", params=params, cast=page(VectorStore)))

    def retrieve(self, vector_store_id: str) -> Any:
        return self._call(Req("GET", f"/v1/vector_stores/{vector_store_id}", cast=as_model(VectorStore)))

    def update(self, vector_store_id: str, **params: Any) -> Any:
        return self._call(Req("POST", f"/v1/vector_stores/{vector_store_id}", json=clean(params),
                              cast=as_model(VectorStore)))

    def delete(self, vector_store_id: str) -> Any:
        return self._call(Req("DELETE", f"/v1/vector_stores/{vector_store_id}", cast=as_model(Deleted)))

    def search(self, vector_store_id: str, *, query: Union[str, List[str]], max_num_results: Optional[int] = None,
               filters: Optional[Mapping[str, Any]] = None, **params: Any) -> Any:
        body = clean(dict(params, query=query, max_num_results=max_num_results, filters=filters))
        return self._call(Req("POST", f"/v1/vector_stores/{vector_store_id}/search", json=body,
                              cast=page(VectorStoreSearchResult)))


class Rag(Resource):
    """Retrieval: adding files to a vector store in one call, and answering from what it holds."""

    def ingest(self, **params: Any) -> Any:
        return self._call(Req("POST", "/v1/rag/ingest", json=clean(params), cast=plain))

    def query(self, *, model: str, messages: Sequence[Mapping[str, Any]], **params: Any) -> Any:
        body = dict(params, model=model, messages=list(messages))
        return self._call(_post("/v1/rag/query", body, as_model(ChatCompletion)))


# --- Search, OCR and video ------------------------------------------------------------------


class SearchTools(Resource):
    def list(self) -> Any:
        """The search tools this key may use."""
        return self._call(Req("GET", "/v1/search/tools", cast=page(SearchTool)))


class Search(Resource):
    def __init__(self, client: Any) -> None:
        super().__init__(client)
        self.tools = SearchTools(client)

    def create(self, *, search_tool_name: str, query: str, max_results: Optional[int] = None,
               search_domain_filter: Optional[List[str]] = None, country: Optional[str] = None,
               max_tokens_per_page: Optional[int] = None) -> Any:
        """Searches the web with a search tool, answering its results in one shape."""
        body = clean({"search_tool_name": search_tool_name, "query": query, "max_results": max_results,
                      "search_domain_filter": search_domain_filter, "country": country,
                      "max_tokens_per_page": max_tokens_per_page})
        return self._call(Req("POST", "/v1/search", json=body, cast=as_model(SearchResponse)))


class Ocr(Resource):
    def process(self, *, model: str, document: Union[Mapping[str, Any], str], **params: Any) -> Any:
        """Reads a document's text. ``document`` is a ``{"type": ...}`` object, a URL, or a
        ``file-...`` id of a file uploaded to ``files``."""
        if isinstance(document, str):
            if document.startswith("file-"):
                document = {"type": "file", "file_id": document}
            else:
                document = {"type": "document_url", "document_url": document}
        return self._call(_post("/v1/ocr", dict(params, model=model, document=dict(document)), as_model(OcrResponse)))


class Videos(Resource):
    def create(self, *, prompt: str, model: Optional[str] = None, seconds: Union[str, int, None] = None,
               size: Optional[str] = None, input_reference: Optional[FileInput] = None, **params: Any) -> Any:
        """Starts making a video. It is paid for, by the second, once it has completed."""
        fields = dict(params, prompt=prompt, model=model, seconds=str(seconds) if seconds is not None else None,
                      size=size)
        if input_reference is not None:
            files = [("input_reference", file_part(input_reference, "reference.png"))]
            return self._call(Req("POST", "/v1/videos", data=form_fields(_body(fields)), files=files,
                                  headers=_routing(params), cast=as_model(Video)))
        return self._call(_post("/v1/videos", fields, as_model(Video)))

    def retrieve(self, video_id: str) -> Any:
        return self._call(Req("GET", f"/v1/videos/{video_id}", cast=as_model(Video)))

    def list(self, *, after: Optional[str] = None, limit: Optional[int] = None, order: Optional[str] = None) -> Any:
        return self._call(Req("GET", "/v1/videos", params={"after": after, "limit": limit, "order": order},
                              cast=page(Video)))

    def download_content(self, video_id: str, *, variant: str = "video") -> Any:
        """The finished video's bytes, or its ``thumbnail`` or ``spritesheet``."""
        return self._call(Req("GET", f"/v1/videos/{video_id}/content", params={"variant": variant}, raw=True))

    def remix(self, video_id: str, *, prompt: str) -> Any:
        return self._call(Req("POST", f"/v1/videos/{video_id}/remix", json={"prompt": prompt}, cast=as_model(Video)))

    def delete(self, video_id: str) -> Any:
        return self._call(Req("DELETE", f"/v1/videos/{video_id}", cast=as_model(Deleted)))

    def poll(self, video_id: str, *, interval: float = 5.0, max_wait: float = 1800.0) -> Any:
        """Looks at a video until it has completed or failed, and answers it."""
        if self._c._is_async:
            return self._apoll(video_id, interval, max_wait)
        deadline = time.monotonic() + max_wait
        while True:
            v = self.retrieve(video_id)
            if v.ended or time.monotonic() >= deadline:
                return v
            time.sleep(interval)

    async def _apoll(self, video_id: str, interval: float, max_wait: float) -> Any:
        deadline = time.monotonic() + max_wait
        while True:
            v = await self.retrieve(video_id)
            if v.ended or time.monotonic() >= deadline:
                return v
            await asyncio.sleep(interval)

    def create_and_poll(self, *, interval: float = 5.0, max_wait: float = 1800.0, **params: Any) -> Any:
        """Makes a video and waits for it to end."""
        if self._c._is_async:
            async def run() -> Any:
                v = await self.create(**params)
                return await self._apoll(v.id, interval, max_wait)

            return run()
        v = self.create(**params)
        return self.poll(v.id, interval=interval, max_wait=max_wait)
