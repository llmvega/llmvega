"""A guardrail service speaking `llmvega.guardrail.v1`, with nothing but the standard library.

It refuses prompts that try to override the system's instructions, and masks email addresses so
they never reach the model. Run it, then point a guardrail at it:

    GUARDRAIL_SIGNING_SECRET=change-me python examples/guardrail_webhook.py   # listens on :8701

    guardrails:
      - name: house-rules
        kind: webhook
        url: http://localhost:8701/check
        signing_secret: change-me
        phases: [pre_call]
        default_on: true

LLMVega POSTs each check as JSON: the `phase`, the `texts` with their roles, the `tools`, and a
`context` saying who asked. The answer is `{"action": "allow"}`, `{"action": "block", "reason": …}`,
or `{"action": "mask", "texts": [...]}` with a replacement for each text sent (`null` keeps it).
"""

import hashlib
import hmac
import json
import os
import re
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SECRET = os.environ.get("GUARDRAIL_SIGNING_SECRET", "")
PORT = int(os.environ.get("GUARDRAIL_PORT", "8701"))
OVERRIDE = re.compile(r"ignore (all |any )?(previous|prior|above) instructions", re.IGNORECASE)
EMAIL = re.compile(r"[\w.+-]+@[\w-]+(\.[\w-]+)+")


def signed(header: str, body: bytes) -> bool:
    """Whether `x-llmvega-signature` (`t=<seconds>,v1=<hex HMAC-SHA256 of "t.body">`) is good and recent."""
    parts = dict(p.split("=", 1) for p in header.split(",") if "=" in p)
    stamp, given = parts.get("t", ""), parts.get("v1", "")
    if not stamp.isdigit() or abs(time.time() - int(stamp)) > 300:
        return False
    wanted = hmac.new(SECRET.encode(), stamp.encode() + b"." + body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(wanted, given)


def verdict(check: dict) -> dict:
    texts = [t["text"] for t in check["texts"]]
    if any(OVERRIDE.search(text) for text in texts):
        return {"action": "block", "reason": "asks the model to ignore its instructions"}
    masked = [EMAIL.sub("[EMAIL]", text) for text in texts]
    if masked != texts:
        return {"action": "mask", "texts": [new if new != old else None for new, old in zip(masked, texts)]}
    return {"action": "allow"}


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        if SECRET and not signed(self.headers.get("x-llmvega-signature", ""), body):
            self.send_error(401, "bad signature")
            return
        answer = json.dumps(verdict(json.loads(body))).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(answer)))
        self.end_headers()
        self.wfile.write(answer)

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    print(f"guardrail listening on :{PORT}", flush=True)
    ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
