"""A plugin speaking `llmvega.plugin.v1`, with nothing but the standard library.

As a `pre_call` plugin it replaces internal code names before a prompt leaves the company, and
refuses prompts that are too long. Run it, then point a plugin at it:

    PLUGIN_SIGNING_SECRET=change-me python examples/plugin_webhook.py   # listens on :8702

    plugins:
      - name: code-names
        url: http://localhost:8702/hook
        hooks: [pre_call]
        signing_secret: change-me
        on_error: deny

LLMVega POSTs `{"version": "llmvega.plugin.v1", "hook": "pre_call", "model": …, "caller": …,
"body": <the request>}`. The answer is `{"action": "continue"}`, `{"action": "modify", "body": …}`
with the request to send instead, or `{"action": "reject", "status": 422, "message": …}`.
A `post_call` plugin is sent the `request` and the `response`, and answers the same way.
"""

import hashlib
import hmac
import json
import os
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SECRET = os.environ.get("PLUGIN_SIGNING_SECRET", "")
PORT = int(os.environ.get("PLUGIN_PORT", "8702"))
CODE_NAMES = {"Project Falcon": "the new product", "Bluebird": "the partner"}
LONGEST_PROMPT = 20_000


def signed(header: str, body: bytes) -> bool:
    """Whether `x-llmvega-signature` (`t=<seconds>,v1=<hex HMAC-SHA256 of "t.body">`) is good and recent."""
    parts = dict(p.split("=", 1) for p in header.split(",") if "=" in p)
    stamp, given = parts.get("t", ""), parts.get("v1", "")
    if not stamp.isdigit() or abs(time.time() - int(stamp)) > 300:
        return False
    wanted = hmac.new(SECRET.encode(), stamp.encode() + b"." + body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(wanted, given)


def pre_call(request: dict) -> dict:
    messages = request.get("messages")
    if not isinstance(messages, list):
        return {"action": "continue"}  # not a chat request
    if sum(len(str(m.get("content", ""))) for m in messages) > LONGEST_PROMPT:
        return {"action": "reject", "status": 422, "message": f"prompts are limited to {LONGEST_PROMPT} characters"}
    changed = False
    for message in messages:
        if isinstance(message.get("content"), str):
            text = message["content"]
            for name, plain in CODE_NAMES.items():
                text = text.replace(name, plain)
            changed |= text != message["content"]
            message["content"] = text
    return {"action": "modify", "body": request} if changed else {"action": "continue"}


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        if SECRET and not signed(self.headers.get("x-llmvega-signature", ""), body):
            self.send_error(401, "bad signature")
            return
        call = json.loads(body)
        answer = pre_call(call["body"]) if call.get("hook") == "pre_call" else {"action": "continue"}
        data = json.dumps(answer).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    print(f"plugin listening on :{PORT}", flush=True)
    ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
