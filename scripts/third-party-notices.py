#!/usr/bin/env python3
"""Writes the third-party notices for what LLMVega ships: every crate compiled into the `llmvega`
binary (normal dependencies, on this platform) with its licence texts, and with --dashboard the
dashboard's production packages too. With --spdx it writes an SPDX 2.3 document of the same
crates instead, which image scanners pick up: the binary itself does not record them. Usage:
  scripts/third-party-notices.py [--dashboard] > THIRD_PARTY_NOTICES.md
  scripts/third-party-notices.py --spdx > llmvega.spdx.json
"""
import datetime, json, os, re, subprocess, sys, uuid

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LICENCE_FILE = re.compile(r"^(licen[cs]e|copying|notice|copyright)([-._].*)?$", re.I)


def crates():
    meta = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform",
         subprocess.check_output(["rustc", "-vV"], text=True).split("host: ")[1].split()[0]],
        cwd=ROOT))
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    root = next(p["id"] for p in meta["packages"] if p["name"] == "lv-gateway")
    seen, stack = set(), [root]
    while stack:
        node = nodes[stack.pop()]
        for dep in node["deps"]:
            if any(k["kind"] in (None, "normal") for k in dep["dep_kinds"]) and dep["pkg"] not in seen:
                seen.add(dep["pkg"])
                stack.append(dep["pkg"])
    ours = {p["id"] for p in meta["packages"] if p.get("source") is None}
    return sorted((packages[i] for i in seen - ours), key=lambda p: (p["name"], p["version"]))


def texts(directory):
    out = []
    for name in sorted(os.listdir(directory)):
        path = os.path.join(directory, name)
        if LICENCE_FILE.match(name) and os.path.isfile(path):
            with open(path, encoding="utf-8", errors="replace") as f:
                out.append(f"### {name}\n\n```\n{f.read().strip()}\n```\n")
    return out


def spdx():
    def ident(p):
        return "SPDXRef-" + re.sub(r"[^A-Za-z0-9.-]", "-", f"{p['name']}-{p['version']}")
    version = next(p["version"] for p in json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--no-deps"], cwd=ROOT))["packages"]
        if p["name"] == "lv-gateway")
    packages = [{
        "SPDXID": "SPDXRef-llmvega", "name": "llmvega", "versionInfo": version,
        "downloadLocation": "NOASSERTION", "licenseConcluded": "Apache-2.0", "licenseDeclared": "Apache-2.0",
        "copyrightText": "NOASSERTION", "filesAnalyzed": False,
    }]
    relationships = [{"spdxElementId": "SPDXRef-DOCUMENT", "relationshipType": "DESCRIBES",
                      "relatedSpdxElement": "SPDXRef-llmvega"}]
    for p in crates():
        licence = (p.get("license") or "NOASSERTION").replace("/", " OR ")
        packages.append({
            "SPDXID": ident(p), "name": p["name"], "versionInfo": p["version"],
            "downloadLocation": f"https://crates.io/crates/{p['name']}/{p['version']}",
            "licenseConcluded": "NOASSERTION", "licenseDeclared": licence,
            "copyrightText": "NOASSERTION", "filesAnalyzed": False,
            "externalRefs": [{"referenceCategory": "PACKAGE-MANAGER", "referenceType": "purl",
                              "referenceLocator": f"pkg:cargo/{p['name']}@{p['version']}"}],
        })
        relationships.append({"spdxElementId": "SPDXRef-llmvega", "relationshipType": "DEPENDS_ON",
                              "relatedSpdxElement": ident(p)})
    json.dump({
        "spdxVersion": "SPDX-2.3", "dataLicense": "CC0-1.0", "SPDXID": "SPDXRef-DOCUMENT",
        "name": f"llmvega-{version}",
        "documentNamespace": f"https://spdx.org/spdxdocs/llmvega-{version}-{uuid.uuid4()}",
        "creationInfo": {"created": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
                         "creators": ["Tool: llmvega third-party-notices.py"]},
        "packages": packages, "relationships": relationships,
    }, sys.stdout, indent=1)
    print()


def main():
    if "--spdx" in sys.argv:
        spdx()
        return
    print("# Third-party notices\n")
    print("LLMVega is licensed under the Apache License 2.0. It includes the software below, under the")
    print("licences shown. The pricing catalog's source is credited in NOTICE.\n")
    print("## Rust crates in the `llmvega` binary\n")
    for p in crates():
        print(f"## {p['name']} {p['version']} ({p.get('license') or 'see below'})\n")
        found = texts(os.path.dirname(p["manifest_path"]))
        print("\n".join(found) if found else "(The crate ships no licence file; its licence is the one named above.)\n")
    if "--dashboard" in sys.argv:
        print("## Dashboard packages\n")
        sys.stdout.flush()
        subprocess.run(["node", os.path.join(ROOT, "scripts", "js-licences.mjs"), "--notices"], check=True)


if __name__ == "__main__":
    main()
