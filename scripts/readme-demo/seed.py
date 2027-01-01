"""Seeds the demo gateway for the README recording: people, an organization, teams, keys, budgets,
and 14 days of traffic through the mock provider, shifted back day by day."""
import json, os, random, subprocess, sys, time, urllib.request, urllib.error
from concurrent.futures import ThreadPoolExecutor

GW = "http://127.0.0.1:14001"
MASTER = "sk-master-e2e-0123456789abcdef"
PASSWORD = "a long enough passphrase 42"  # dashboard/e2e/support.ts
PSQL = ["psql", os.environ.get("DEMO_ADMIN_DATABASE_URL", "postgres://postgres@127.0.0.1:6432/lv_demo_readme"), "-Atqc"]
random.seed(7)


def call(method, path, body=None, key=MASTER, ok=(200, 201, 204)):
    req = urllib.request.Request(GW + path, method=method, data=json.dumps(body).encode() if body is not None else None,
                                 headers={"authorization": f"Bearer {key}", "content-type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            txt = r.read()
            return json.loads(txt) if txt else None
    except urllib.error.HTTPError as e:
        if e.code in ok:
            return None
        raise SystemExit(f"{method} {path}: {e.code} {e.read()[:300]}")


def sql(q):
    return subprocess.check_output(PSQL + [q], text=True).strip()


# People
people = [("alex.rivera@acme.example", "Alex Rivera", "owner"), ("priya.shah@acme.example", "Priya Shah", "admin"),
          ("sam.okafor@acme.example", "Sam Okafor", "developer"), ("jordan.lee@acme.example", "Jordan Lee", "viewer")]
for email, name, role in people:
    inv = call("POST", "/admin/v1/invitations", {"email": email, "role": role, "send_email": False})
    urllib.request.urlopen(urllib.request.Request(f"{GW}/auth/invitations/{inv['token']}/accept", method="POST",
                           data=json.dumps({"password": PASSWORD, "name": name}).encode(),
                           headers={"content-type": "application/json"}))

org = call("POST", "/admin/v1/organizations", {"name": "Acme"})
teams = {}
for name, models in [("Search", ["gpt-4o-mini", "gemini-2.5-flash"]),
                     ("Support assistant", ["claude-sonnet-4-5", "claude-haiku-4-5", "gpt-4o", "mistral-large"]),
                     ("Data science", ["gpt-4o", "claude-sonnet-4-5", "gemini-2.5-flash"]),
                     ("Growth", ["gpt-4o", "gpt-4o-mini", "claude-haiku-4-5"])]:
    teams[name] = call("POST", "/admin/v1/teams", {"name": name, "organization_id": org["id"], "models": models})

keys = []  # (key, team, models, weight)
for team, kname, models, weight in [
    ("Search", "search-rerank-api", ["gpt-4o-mini", "gemini-2.5-flash"], 30),
    ("Support assistant", "support-bot-prod", ["claude-sonnet-4-5", "claude-haiku-4-5", "mistral-large"], 34),
    ("Support assistant", "support-evals", ["gpt-4o", "claude-sonnet-4-5"], 6),
    ("Data science", "notebooks", ["gpt-4o", "claude-sonnet-4-5", "gemini-2.5-flash"], 14),
    ("Growth", "campaign-writer", ["gpt-4o", "gpt-4o-mini", "claude-haiku-4-5"], 16)]:
    k = call("POST", "/admin/v1/keys", {"name": kname, "team_id": teams[team]["id"]})
    keys.append((k["key"], team, models, weight))

for bname, amount, team in [("Support monthly", "400", "Support assistant"), ("Data science monthly", "150", "Data science")]:
    b = call("POST", "/admin/v1/budgets", {"name": bname, "max_budget": amount, "soft_budget": str(int(amount) * 8 // 10), "duration": "1mo"})
    call("POST", f"/admin/v1/budgets/{b['id']}/assignments", {"entity_type": "team", "entity_id": teams[team]["id"]})

PROMPTS = {
    "Search": ["Rewrite this search query into three precise queries for our product catalogue: ",
               "Rank these results for the query and explain the top choice briefly: "],
    "Support assistant": ["You are Acme's support assistant. Answer the customer politely using the policy below. Customer: ",
                          "Summarise this support conversation and suggest the next reply: "],
    "Data science": ["Summarise the findings in this analysis and list the three strongest signals: ",
                     "Write SQL that answers the question below, for the schema described: "],
    "Growth": ["Write a short, friendly product update email about the features below: ",
               "Suggest five subject lines for this campaign, under 60 characters each: "],
}
FILLER = ("Our order arrived late and one item was missing from the box, so I would like to know what happens next "
          "and whether the refund goes back to the original card or becomes store credit. ").split()


def one(k):
    key, team, models, _ = k
    model = random.choice(models)
    if model == "mistral-large" and random.random() < 0.6:
        model = "claude-haiku-4-5"
    words = random.randint(1500, 8000)
    text = random.choice(PROMPTS[team]) + " ".join(random.choice(FILLER) for _ in range(words))
    q = random.choice(["What should we do next?", "Give me the short answer.", "Can you summarise this in two sentences please?", "Which option is best and why?", "Draft the reply for me now."]) + " " + " ".join(random.choice(FILLER) for _ in range(random.randint(120, 520)))
    body = {"model": model, "messages": [{"role": "system", "content": text}, {"role": "user", "content": q}]}
    if team == "Support assistant":
        body["user"] = f"customer-{random.randint(1000, 1060)}"
    try:
        call("POST", "/v1/chat/completions", body, key=key, ok=(429, 500, 502, 503))
    except SystemExit:
        pass


weights = [k[3] for k in keys]
for days_ago in range(13, -1, -1):
    weekday = (time.gmtime().tm_wday - days_ago) % 7
    n = int(random.randint(350, 550) * (0.45 if weekday >= 5 else 1.0) * (1 + (13 - days_ago) * 0.03))
    start = sql("select now()")
    with ThreadPoolExecutor(40) as pool:
        list(pool.map(one, random.choices(keys, weights, k=n)))
    time.sleep(1.5)
    if days_ago:
        sql(f"update request_logs set started_at = started_at - interval '{days_ago} days', "
            f"first_token_at = first_token_at - interval '{days_ago} days', ended_at = ended_at - interval '{days_ago} days' "
            f"where started_at >= '{start}'")
        sql(f"update usage_daily set day = day - {days_ago} where day >= (timestamptz '{start}')::date")
    print(f"day -{days_ago}: {n} requests", flush=True)

print("request_logs:", sql("select count(*) from request_logs"), " days:", sql("select count(distinct day) from usage_daily"),
      " spend:", sql("select round(sum(spend)::numeric, 2) from usage_daily where dimension_type = 'team'") or "?")
