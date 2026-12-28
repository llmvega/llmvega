"""The official Anthropic SDK, pointed at LLMVega. Any model group answers, whatever its provider.

    LLMVEGA_API_KEY=sk-... uv run --with anthropic examples/anthropic_sdk.py

LLMVEGA_BASE_URL defaults to http://localhost:4000. LLMVEGA_MODEL names a model group.
"""

import os

import anthropic

client = anthropic.Anthropic(
    base_url=os.environ.get("LLMVEGA_BASE_URL", "http://localhost:4000"),
    api_key=os.environ["LLMVEGA_API_KEY"],
)
model = os.environ.get("LLMVEGA_MODEL", "claude")

message = client.messages.create(
    model=model, max_tokens=200, messages=[{"role": "user", "content": "Say hello in one line."}]
)
print("reply:", "".join(block.text for block in message.content if block.type == "text"))
print("tokens:", message.usage.input_tokens, "in,", message.usage.output_tokens, "out")

with client.messages.stream(
    model=model, max_tokens=200, messages=[{"role": "user", "content": "Count to three."}]
) as stream:
    print("streamed:", "".join(stream.text_stream))
