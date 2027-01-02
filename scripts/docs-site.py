#!/usr/bin/env python3
"""Builds docs.gateway.llmvega.com from the guide (guide/*.md): one HTML page per guide page, with the
guide's order as the menu, a table of contents per page and a search over every heading.

The Markdown is rendered by GitHub's Markdown API, so a page looks as it does on GitHub; it needs a
GitHub token in GITHUB_TOKEN (any token, or the workflow's own), or `gh` signed in. Usage:

  scripts/docs-site.py OUT_DIR

Links between guide pages become links between docs pages; links to the rest of the repository go
to GitHub. Nothing but the Python standard library is used.
"""
import html, json, os, re, subprocess, sys, urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
GUIDE = ROOT / "guide"
REPO = "llmvega/llmvega-gateway"
BLOB = f"https://github.com/{REPO}/blob/main/"
TREE = f"https://github.com/{REPO}/tree/main/"
SITE = "https://docs.gateway.llmvega.com"

# The menu: the guide's own order (guide/README.md).
SECTIONS = [
    ("", ["README.md"]),
    ("Using it", ["getting-started.md", "concepts.md", "migrating.md", "deployment.md",
                  "sdk-and-cli.md", "dashboard.md", "langfuse.md", "langsmith.md", "datadog.md", "troubleshooting.md", "providers.md"]),
    ("Reference", ["reference/configuration.md", "reference/errors.md",
                   "reference/openai-compatible-providers.md"]),
]


def token():
    if os.environ.get("GITHUB_TOKEN"):
        return os.environ["GITHUB_TOKEN"]
    return subprocess.check_output(["gh", "auth", "token"], text=True).strip()


def render(markdown, auth):
    body = json.dumps({"text": markdown, "mode": "markdown", "context": REPO}).encode()
    req = urllib.request.Request("https://api.github.com/markdown", data=body, method="POST", headers={
        "Authorization": f"Bearer {auth}", "Accept": "application/vnd.github+json",
        "Content-Type": "application/json", "X-GitHub-Api-Version": "2022-11-28"})
    with urllib.request.urlopen(req, timeout=60) as r:
        return r.read().decode()


def out_name(src):
    """guide/README.md -> index.html, guide/reference/errors.md -> reference/errors.html"""
    return "index.html" if src == "README.md" else src[:-3] + ".html"


def slug(text, seen):
    """GitHub's heading anchors: lower case, punctuation dropped, spaces to hyphens, numbered when
    repeated."""
    s = re.sub(r"[^\w\- ]", "", text.strip().lower()).replace(" ", "-")
    n = seen.get(s, 0)
    seen[s] = n + 1
    return s if n == 0 else f"{s}-{n}"


def rewrite_link(href, page):
    if re.match(r"^[a-z]+:|^#|^//", href):
        return href
    path, _, frag = href.partition("#")
    target = (GUIDE / page).parent.joinpath(path).resolve()
    frag = f"#{frag}" if frag else ""
    try:
        inside = target.relative_to(GUIDE).as_posix()
    except ValueError:
        inside = None
    if inside is not None and inside.endswith(".md"):
        rel = os.path.relpath(GUIDE / out_name(inside), (GUIDE / page).parent)
        return rel.replace(os.sep, "/") + frag
    repo_path = target.relative_to(ROOT).as_posix()
    return (TREE if href.rstrip("#").endswith("/") or target.is_dir() else BLOB) + repo_path + frag


def build_page(src, auth):
    text = (GUIDE / src).read_text()
    title = re.search(r"^# (.+)$", text, re.M).group(1).strip()
    body = render(text, auth)
    # Wide tables scroll sideways on their own, not the whole page.
    body = re.sub(r"</?markdown-accessiblity-table>", "", body)
    body = body.replace("<table", '<div class="table"><table').replace("</table>", "</table></div>")
    body = re.sub(r'href="([^"]+)"', lambda m: f'href="{html.escape(rewrite_link(html.unescape(m.group(1)), src))}"', body)
    seen, toc = {}, []

    def heading(m):
        level, inner = m.group(1), m.group(2)
        plain = html.unescape(re.sub(r"<[^>]+>", "", inner))
        anchor = slug(plain, seen)
        if level in ("2", "3"):
            toc.append((int(level), plain, anchor))
        return (f'<h{level} id="{anchor}"><a class="anchor" href="#{anchor}" aria-label="Link to this section">#</a>'
                f"{inner}</h{level}>")

    body = re.sub(r'<h([1-4])(?: [^>]*)?>(.*?)</h\1>', heading, body, flags=re.S)
    return title, body, toc


def summary(title, body):
    """The page's first paragraph as plain text, cut to about 155 characters, for search results."""
    first = re.search(r"<p>(.*?)</p>", body, re.S)
    text = re.sub(r"\s+", " ", html.unescape(re.sub(r"<[^>]+>", "", first.group(1)))).strip() if first else ""
    if not text:
        return f"LLMVega Gateway documentation: {title}."
    if len(text) > 155:
        text = text[:152].rsplit(" ", 1)[0].rstrip(",;:") + "…"
    return text


def canonical_url(src):
    return f"{SITE}/{'' if src == 'README.md' else out_name(src)}"


def page_html(src, title, body, toc, nav, depth):
    up = "../" * depth
    nav_html = []
    for section, items in nav:
        if section:
            nav_html.append(f'<p class="nav-head">{html.escape(section)}</p>')
        nav_html.append("<ul>")
        for item_src, item_title in items:
            cur = ' aria-current="page"' if item_src == src else ""
            nav_html.append(f'<li><a href="{up}{out_name(item_src)}"{cur}>{html.escape(item_title)}</a></li>')
        nav_html.append("</ul>")
    toc_html = "".join(
        f'<li class="l{lvl}"><a href="#{a}">{html.escape(t)}</a></li>' for lvl, t, a in toc)
    toc_block = f'<nav class="toc" aria-label="On this page"><p class="nav-head">On this page</p><ul>{toc_html}</ul></nav>' if toc else ""
    page_title = "LLMVega Gateway docs" if src == "README.md" else f"{title} · LLMVega Gateway docs"
    canonical = canonical_url(src)
    desc = html.escape(summary(title, body))
    return f"""<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{html.escape(page_title)}</title>
<meta name="description" content="{desc}">
<link rel="canonical" href="{canonical}">
<meta property="og:title" content="{html.escape(page_title)}">
<meta property="og:description" content="{desc}">
<meta property="og:url" content="{canonical}">
<meta property="og:type" content="article">
<meta property="og:site_name" content="LLMVega Gateway docs">
<meta property="og:image" content="https://gateway.llmvega.com/og.png">
<meta name="twitter:card" content="summary_large_image">
<link rel="icon" href="{up}favicon.svg" type="image/svg+xml">
<link rel="stylesheet" href="{up}site.css">
</head>
<body>
<header class="top">
  <a class="brand" href="{up}index.html"><img class="mark" src="{up}favicon.svg" alt="" width="28" height="28">LLMVega Gateway <span>docs</span></a>
  <input id="search" type="search" placeholder="Search the docs" aria-label="Search the docs" autocomplete="off">
  <nav class="links"><a href="https://gateway.llmvega.com">Home</a><a href="https://github.com/{REPO}">GitHub</a></nav>
  <button class="menu" aria-controls="side" aria-expanded="false">Menu</button>
</header>
<div id="results" hidden></div>
<div class="layout">
  <nav id="side" class="side" aria-label="Guide">{''.join(nav_html)}</nav>
  <main class="doc">
    {body}
    <p class="edit"><a href="{BLOB}guide/{src}">Edit this page on GitHub</a> · <a href="https://llmvega.com/privacy.html">Privacy</a> · <a href="#" onclick="return lvCookieSettings()">Cookie settings</a></p>
  </main>
  {toc_block}
</div>
<script>window.SITE_ROOT = "{up}";</script>
<script src="{up}site.js" defer></script>
<script src="https://llmvega.com/consent.js" defer></script>
</body>
</html>
"""


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    out = Path(sys.argv[1])
    out.mkdir(parents=True, exist_ok=True)
    auth = token()
    pages, index = {}, []
    for _, items in SECTIONS:
        for src in items:
            pages[src] = build_page(src, auth)
    nav = [(section, [(s, pages[s][0]) for s in items]) for section, items in SECTIONS]
    for src, (title, body, toc) in pages.items():
        dest = out / out_name(src)
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_text(page_html(src, title, body, toc, nav, src.count("/")))
        index.append({"t": title, "u": out_name(src), "h": [[t, a] for _, t, a in toc]})
        print(f"docs-site: {out_name(src)}", file=sys.stderr)
    (out / "search.json").write_text(json.dumps(index, separators=(",", ":")))
    assets = ROOT / "scripts" / "docs-site"
    for name in ("site.css", "site.js", "favicon.svg"):
        (out / name).write_text((assets / name).read_text())
    site = "https://docs.gateway.llmvega.com/"
    urls = "".join(f"  <url><loc>{canonical_url(src)}</loc></url>\n" for src in pages)
    (out / "sitemap.xml").write_text(
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        f'<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n{urls}</urlset>\n'
    )
    (out / "robots.txt").write_text(f"User-agent: *\nAllow: /\n\nSitemap: {site}sitemap.xml\n")
    (out / "CNAME").write_text("docs.gateway.llmvega.com\n")
    (out / ".nojekyll").write_text("")


if __name__ == "__main__":
    main()
