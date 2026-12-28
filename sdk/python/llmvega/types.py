"""Typed answers from the gateway, as Pydantic v2 models.

Every model keeps fields it does not name (``extra="allow"``), so what a provider adds is never
lost; read them as attributes or through ``model_extra``. Every answer also carries
``response_meta``: what the gateway's headers said about the call.
"""

from __future__ import annotations

from typing import Any, Dict, Generic, List, Optional, TypeVar, Union

from pydantic import BaseModel, ConfigDict, PrivateAttr

T = TypeVar("T")


class ResponseMeta(BaseModel):
    """What the gateway said about a call in its headers."""

    model_config = ConfigDict(extra="allow")

    status_code: int = 200
    call_id: Optional[str] = None
    model_group: Optional[str] = None
    deployment_id: Optional[str] = None
    attempts: Optional[int] = None
    fallbacks: List[str] = []
    #: What the call cost in dollars, where the gateway says so.
    cost: Optional[float] = None
    cache: Optional[str] = None
    #: A management object's version, for ``if_match``.
    etag: Optional[str] = None
    headers: Dict[str, str] = {}

    @classmethod
    def of(cls, status_code: int, headers: Any) -> "ResponseMeta":
        h = {k.lower(): v for k, v in headers.items()}

        def number(name: str, kind: type) -> Any:
            try:
                return kind(h[name]) if name in h else None
            except ValueError:
                return None

        return cls(
            status_code=status_code,
            call_id=h.get("x-llmvega-call-id"),
            model_group=h.get("x-llmvega-model-group"),
            deployment_id=h.get("x-llmvega-deployment-id"),
            attempts=number("x-llmvega-attempts", int),
            fallbacks=[f for f in h.get("x-llmvega-fallbacks", "").split(",") if f],
            cost=number("x-llmvega-response-cost", float),
            cache=h.get("x-llmvega-cache"),
            etag=h.get("etag"),
            headers=h,
        )


class LvModel(BaseModel):
    """The base of every answer: unknown fields kept, plus the call's ``response_meta``."""

    model_config = ConfigDict(extra="allow", populate_by_name=True, protected_namespaces=())
    _meta: Optional[ResponseMeta] = PrivateAttr(default=None)

    @property
    def response_meta(self) -> Optional[ResponseMeta]:
        return self._meta

    def to_dict(self) -> Dict[str, Any]:
        return self.model_dump(exclude_none=True)


class Usage(LvModel):
    prompt_tokens: int = 0
    completion_tokens: int = 0
    total_tokens: int = 0


# --- Chat -----------------------------------------------------------------------------------


class FunctionCall(LvModel):
    name: Optional[str] = None
    arguments: Optional[str] = None


class ToolCall(LvModel):
    id: Optional[str] = None
    type: Optional[str] = "function"
    index: Optional[int] = None
    function: Optional[FunctionCall] = None


class ChatMessage(LvModel):
    role: str = "assistant"
    content: Optional[Any] = None
    tool_calls: Optional[List[ToolCall]] = None
    refusal: Optional[str] = None
    reasoning_content: Optional[str] = None


class ChatChoice(LvModel):
    index: int = 0
    message: ChatMessage
    finish_reason: Optional[str] = None


class ChatCompletion(LvModel):
    id: str = ""
    object: str = "chat.completion"
    created: int = 0
    model: str = ""
    choices: List[ChatChoice] = []
    usage: Optional[Usage] = None

    @property
    def text(self) -> str:
        """The first choice's text, or ``""``."""
        if not self.choices or not isinstance(self.choices[0].message.content, str):
            return ""
        return self.choices[0].message.content


class ChunkDelta(LvModel):
    role: Optional[str] = None
    content: Optional[str] = None
    tool_calls: Optional[List[ToolCall]] = None
    reasoning_content: Optional[str] = None


class ChunkChoice(LvModel):
    index: int = 0
    delta: ChunkDelta = ChunkDelta()
    finish_reason: Optional[str] = None


class ChatCompletionChunk(LvModel):
    id: str = ""
    object: str = "chat.completion.chunk"
    created: int = 0
    model: str = ""
    choices: List[ChunkChoice] = []
    usage: Optional[Usage] = None


class Completion(LvModel):
    id: str = ""
    object: str = "text_completion"
    model: str = ""
    choices: List[Dict[str, Any]] = []
    usage: Optional[Usage] = None


# --- Embeddings, images, audio, moderation, rerank -------------------------------------------


class Embedding(LvModel):
    index: int = 0
    embedding: Union[List[float], str] = []
    object: str = "embedding"


class EmbeddingResponse(LvModel):
    object: str = "list"
    data: List[Embedding] = []
    model: str = ""
    usage: Optional[Usage] = None


class Image(LvModel):
    url: Optional[str] = None
    b64_json: Optional[str] = None
    revised_prompt: Optional[str] = None


class ImagesResponse(LvModel):
    created: int = 0
    data: List[Image] = []


class Transcription(LvModel):
    text: str = ""


class ModerationResponse(LvModel):
    id: str = ""
    model: str = ""
    results: List[Dict[str, Any]] = []


class RerankResult(LvModel):
    index: int
    relevance_score: float
    document: Optional[Any] = None


class RerankResponse(LvModel):
    id: Optional[str] = None
    results: List[RerankResult] = []


class Response(LvModel):
    """A Responses API response."""

    id: str = ""
    object: str = "response"
    status: Optional[str] = None
    model: str = ""
    output: List[Dict[str, Any]] = []
    usage: Optional[Dict[str, Any]] = None

    @property
    def output_text(self) -> str:
        """The text of every output message, joined."""
        parts = []
        for item in self.output:
            for c in item.get("content") or []:
                if isinstance(c, dict) and c.get("type") == "output_text":
                    parts.append(c.get("text", ""))
        return "".join(parts)


class Message(LvModel):
    """An Anthropic Messages API message."""

    id: str = ""
    type: str = "message"
    role: str = "assistant"
    model: str = ""
    content: List[Dict[str, Any]] = []
    stop_reason: Optional[str] = None
    usage: Optional[Dict[str, Any]] = None


class Model(LvModel):
    id: str
    object: str = "model"
    owned_by: Optional[str] = None


# --- Files, batches, vector stores -----------------------------------------------------------


class FileObject(LvModel):
    id: str
    object: str = "file"
    bytes: int = 0
    filename: str = ""
    purpose: str = ""
    created_at: int = 0
    expires_at: Optional[int] = None


class Batch(LvModel):
    id: str
    object: str = "batch"
    endpoint: str = ""
    status: str = ""
    input_file_id: Optional[str] = None
    output_file_id: Optional[str] = None
    error_file_id: Optional[str] = None
    request_counts: Optional[Dict[str, int]] = None
    usage: Optional[Dict[str, Any]] = None


class VectorStore(LvModel):
    id: str
    object: str = "vector_store"
    name: Optional[str] = None
    status: Optional[str] = None
    file_counts: Optional[Dict[str, int]] = None


class VectorStoreFile(LvModel):
    id: str
    object: str = "vector_store.file"
    status: Optional[str] = None
    vector_store_id: Optional[str] = None
    last_error: Optional[Any] = None


class VectorStoreSearchResult(LvModel):
    file_id: str = ""
    filename: Optional[str] = None
    score: float = 0.0
    content: List[Dict[str, Any]] = []
    attributes: Optional[Dict[str, Any]] = None


class Deleted(LvModel):
    id: str = ""
    object: Optional[str] = None
    deleted: bool = True


# --- Search, OCR, video ----------------------------------------------------------------------


class SearchResult(LvModel):
    title: str = ""
    url: str = ""
    snippet: str = ""
    date: Optional[str] = None
    last_updated: Optional[str] = None


class SearchResponse(LvModel):
    object: str = "search"
    results: List[SearchResult] = []


class SearchTool(LvModel):
    name: str
    description: Optional[str] = None
    provider: Optional[str] = None


class OcrPage(LvModel):
    index: int = 0
    markdown: str = ""


class OcrResponse(LvModel):
    model: str = ""
    pages: List[OcrPage] = []
    usage_info: Optional[Dict[str, Any]] = None

    @property
    def text(self) -> str:
        return "\n\n".join(p.markdown.strip() for p in self.pages if p.markdown.strip())


class Video(LvModel):
    id: str
    object: str = "video"
    model: str = ""
    status: str = ""
    progress: int = 0
    seconds: Optional[str] = None
    size: Optional[str] = None
    prompt: Optional[str] = None
    remixed_from_video_id: Optional[str] = None
    error: Optional[Dict[str, Any]] = None
    created_at: Optional[int] = None
    completed_at: Optional[int] = None
    #: Dollars, once the video has ended and been charged.
    cost: Optional[str] = None

    @property
    def ended(self) -> bool:
        return self.status in ("completed", "failed")


# --- Lists and management objects ------------------------------------------------------------


class Page(LvModel, Generic[T]):
    """One page of a list. ``next_cursor`` (management lists) or ``last_id`` with ``has_more``
    (OpenAI-style lists) leads to the next."""

    data: List[T] = []
    has_more: bool = False
    next_cursor: Optional[str] = None
    first_id: Optional[str] = None
    last_id: Optional[str] = None

    def __iter__(self):  # type: ignore[override]
        return iter(self.data)

    def __len__(self) -> int:
        return len(self.data)


class AdminObject(LvModel):
    """A management API object: every field it has, as attributes or by key."""

    def __getitem__(self, key: str) -> Any:
        return self.to_dict()[key]

    def get(self, key: str, default: Any = None) -> Any:
        return self.to_dict().get(key, default)
