"""LLMVega's own Python SDK: the same calls, plus what the gateway did with each one.

    cd sdk/python && maturin build --release -o dist && pip install dist/llmvega-*.whl
    LLMVEGA_API_KEY=sk-... python examples/llmvega_sdk.py

The client reads LLMVEGA_BASE_URL (default http://localhost:4000) and LLMVEGA_API_KEY.
LLMVEGA_MODEL names a model group.
"""

import os

import llmvega

client = llmvega.Client()
model = os.environ.get("LLMVEGA_MODEL", "gpt")

reply = client.chat.completions.create(
    model=model, messages=[{"role": "user", "content": "Say hello in one line."}], tags=["examples"]
)
print("reply:", reply.text)
print("answered by:", reply.response_meta.model_group, "cost:", reply.response_meta.cost)

with client.chat.completions.create(
    model=model, messages=[{"role": "user", "content": "Count to three."}], stream=True
) as stream:
    chunks = list(stream)
whole = llmvega.stream_chunk_builder(chunks)
print("streamed:", whole.text)
