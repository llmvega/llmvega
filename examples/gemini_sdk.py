"""Google's Gen AI SDK, pointed at LLMVega. Any model group answers, whatever its provider.

    LLMVEGA_API_KEY=sk-... uv run --with google-genai examples/gemini_sdk.py

LLMVEGA_BASE_URL defaults to http://localhost:4000. LLMVEGA_MODEL names a model group.
"""

import os

from google import genai
from google.genai import types

client = genai.Client(
    api_key=os.environ["LLMVEGA_API_KEY"],
    http_options=types.HttpOptions(
        base_url=os.environ.get("LLMVEGA_BASE_URL", "http://localhost:4000"), api_version="v1beta"
    ),
)
model = os.environ.get("LLMVEGA_MODEL", "gemini")

response = client.models.generate_content(model=model, contents="Say hello in one line.")
print("reply:", response.text)
print("tokens:", response.usage_metadata.prompt_token_count, "in,", response.usage_metadata.candidates_token_count, "out")

streamed = client.models.generate_content_stream(model=model, contents="Count to three.")
print("streamed:", "".join(chunk.text or "" for chunk in streamed))
