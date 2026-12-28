"""Retrieval-augmented generation through LLMVega's vector stores, with the official OpenAI SDK.

Files are uploaded, cut into pieces and embedded by the gateway, searched by meaning, and what is
found is given to the model with the question. Needs a gateway with a database that has pgvector,
and `vector_stores: {embedding_model: <a model group>}` in its configuration.

    LLMVEGA_API_KEY=sk-... uv run --with openai examples/rag.py

LLMVEGA_BASE_URL defaults to http://localhost:4000. LLMVEGA_MODEL names the model that answers.
"""

import os
import time

from openai import OpenAI

client = OpenAI(
    base_url=os.environ.get("LLMVEGA_BASE_URL", "http://localhost:4000") + "/v1",
    api_key=os.environ["LLMVEGA_API_KEY"],
)
model = os.environ.get("LLMVEGA_MODEL", "gpt")

DOCUMENTS = {
    "holidays.txt": "Staff have 25 days of paid holiday a year, plus public holidays. "
    "Unused days carry over until the end of March.",
    "expenses.txt": "Train travel is booked in standard class. Meals while travelling are "
    "covered up to 40 pounds a day with receipts.",
}

store = client.vector_stores.create(name="handbook")
for name, text in DOCUMENTS.items():
    uploaded = client.files.create(file=(name, text.encode()), purpose="assistants")
    client.vector_stores.files.create(vector_store_id=store.id, file_id=uploaded.id)

# Files are embedded in the background; wait until every one is done.
for _ in range(60):
    counts = client.vector_stores.retrieve(store.id).file_counts
    if counts.in_progress == 0:
        break
    time.sleep(0.5)
print("files ready:", counts.completed, "failed:", counts.failed)

question = "How many days of holiday do staff get?"
found = client.vector_stores.search(vector_store_id=store.id, query=question, max_num_results=2)
context = "\n".join(part.text for result in found.data for part in result.content)
print("found in:", ", ".join(result.filename for result in found.data))

reply = client.chat.completions.create(
    model=model,
    messages=[
        {"role": "system", "content": "Answer only from the handbook extracts the user gives."},
        {"role": "user", "content": f"Handbook extracts:\n{context}\n\nQuestion: {question}"},
    ],
)
print("answer:", reply.choices[0].message.content)

client.vector_stores.delete(store.id)
