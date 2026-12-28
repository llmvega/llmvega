"""The official OpenAI SDK, pointed at LLMVega: a reply, a streamed reply, and embeddings.

    LLMVEGA_API_KEY=sk-... uv run --with openai examples/openai_sdk.py

LLMVEGA_BASE_URL defaults to http://localhost:4000. LLMVEGA_MODEL and LLMVEGA_EMBEDDING_MODEL
name model groups from your configuration.
"""

import os

from openai import OpenAI

client = OpenAI(
    base_url=os.environ.get("LLMVEGA_BASE_URL", "http://localhost:4000") + "/v1",
    api_key=os.environ["LLMVEGA_API_KEY"],
)
model = os.environ.get("LLMVEGA_MODEL", "gpt")

reply = client.chat.completions.create(model=model, messages=[{"role": "user", "content": "Say hello in one line."}])
print("reply:", reply.choices[0].message.content)
print("tokens:", reply.usage.prompt_tokens, "in,", reply.usage.completion_tokens, "out")

# LLMVega says what a call cost, and which deployment answered, in response headers.
raw = client.chat.completions.with_raw_response.create(
    model=model, messages=[{"role": "user", "content": "And once more."}]
)
print("cost:", raw.headers.get("x-llmvega-response-cost"))

stream = client.chat.completions.create(
    model=model, messages=[{"role": "user", "content": "Count to three."}], stream=True
)
print("streamed:", "".join(chunk.choices[0].delta.content or "" for chunk in stream if chunk.choices))

embedding_model = os.environ.get("LLMVEGA_EMBEDDING_MODEL")
if embedding_model:
    vectors = client.embeddings.create(model=embedding_model, input=["first text", "second text"])
    print("embeddings:", len(vectors.data), "of", len(vectors.data[0].embedding), "numbers")
