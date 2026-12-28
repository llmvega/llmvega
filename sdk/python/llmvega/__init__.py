"""LLMVega: a Python client for the LLMVega LLM gateway.

    import llmvega

    client = llmvega.Client(base_url="http://localhost:4000", api_key="sk-...")
    reply = client.chat.completions.create(model="gpt", messages=[{"role": "user", "content": "Hi"}])
    print(reply.text, reply.response_meta.cost)

Or, without a gateway, through the router built into the package:

    router = llmvega.Router(model_list=[{"model_name": "gpt", "model": "openai/gpt-4o"}])
    reply = router.chat.completions.create(model="gpt", messages=[...])
    reply = llmvega.completion(model="openai/gpt-4o", messages=[...])
"""

__version__ = "0.1.0"

from ._errors import *  # noqa: E402,F401,F403
from ._errors import __all__ as _error_names  # noqa: E402
from ._client import AsyncClient, Client  # noqa: E402
from ._streaming import AsyncStream, Stream, stream_chunk_builder  # noqa: E402
from . import types  # noqa: E402
from .types import AdminObject, Page, ResponseMeta  # noqa: E402
from .router import AsyncRouter, Router  # noqa: E402
from .budget import BudgetManager  # noqa: E402
from .hooks import CustomLogger, callbacks, failure_callback, success_callback  # noqa: E402
from .costs import *  # noqa: E402,F401,F403
from .costs import __all__ as _cost_names  # noqa: E402
from . import custom  # noqa: E402
from .custom import CustomLLM, CustomLLMError, custom_provider_map  # noqa: E402
from .functions import *  # noqa: E402,F401,F403
from .functions import __all__ as _function_names  # noqa: E402

__all__ = [
    "__version__",
    "Client",
    "AsyncClient",
    "Stream",
    "AsyncStream",
    "stream_chunk_builder",
    "types",
    "AdminObject",
    "Page",
    "ResponseMeta",
    "Router",
    "AsyncRouter",
    "BudgetManager",
    "CustomLogger",
    "callbacks",
    "success_callback",
    "failure_callback",
    "custom",
    "CustomLLM",
    "CustomLLMError",
    "custom_provider_map",
    *_cost_names,
    *_function_names,
    *_error_names,
]
