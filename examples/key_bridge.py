"""An `auth` plugin that keeps the keys of the gateway you are leaving working, each acting as the
LLMVega key that replaces it, while your applications move to their new keys. Nothing but the
standard library.

KEY_MAP names a JSON file mapping the SHA-256 digest (hex) of each old key to the id of its
LLMVega key, so the file holds no usable secret:

    {"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08": "<key id>"}

Run it, then point a plugin at it (guide/migrating.md):

    echo "KEY_BRIDGE_SECRET=$(openssl rand -hex 32)" >>llmvega.env   # the gateway needs 32 or more
    set -a; . ./llmvega.env; set +a
    KEY_MAP=key-map.json python3 examples/key_bridge.py   # listens on :8703

    plugins:
      - name: old-keys
        url: http://127.0.0.1:8703/
        hooks: [auth]
        signing_secret: "${env:KEY_BRIDGE_SECRET}"

LLMVega asks it about every credential that is not one of its own keys, with
`{"version": "llmvega.plugin.v1", "hook": "auth", "token": …}`, and keeps each answer for a minute
(`cache_secs`). The answer is `{"allow": true, "key_id": …}` to act as that key, with its models,
budgets and limits, or `{"allow": false}`.
"""

import hashlib
import hmac
import json
import os
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SECRET = os.environ.get("KEY_BRIDGE_SECRET", "")
PORT = int(os.environ.get("KEY_BRIDGE_PORT", "8703"))
with open(os.environ.get("KEY_MAP", "key-map.json")) as f:
    KEYS = json.load(f)


def signed(header: str, body: bytes) -> bool:
    """Whether `x-llmvega-signature` (`t=<seconds>,v1=<hex HMAC-SHA256 of "t.body">`) is good and recent."""
    parts = dict(p.split("=", 1) for p in header.split(",") if "=" in p)
    stamp, given = parts.get("t", ""), parts.get("v1", "")
    if not stamp.isdigit() or abs(time.time() - int(stamp)) > 300:
        return False
    wanted = hmac.new(SECRET.encode(), stamp.encode() + b"." + body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(wanted, given)


class Hook(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        if not SECRET or not signed(self.headers.get("x-llmvega-signature", ""), body):
            self.send_error(401)
            return
        token = json.loads(body).get("token", "")
        key_id = KEYS.get(hashlib.sha256(token.encode()).hexdigest())
        answer = {"allow": True, "key_id": key_id} if key_id else {"allow": False}
        data = json.dumps(answer).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args):
        pass  # the tokens are secrets; keep them out of the log


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", PORT), Hook).serve_forever()
