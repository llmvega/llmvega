#!/usr/bin/env python3
"""Refreshes config/pricing/catalog.json from a chosen upstream revision.

Prices never change on their own (ADR-014). This is the deliberate step: it fetches one commit, or
reads a file you already have, converts it to our format and prints every price that changed, for
review before committing. Where the data comes from is recorded in catalog.source.json.

    scripts/update-pricing.py --commit <sha>
    scripts/update-pricing.py --file downloaded.json --commit <sha>
"""
import argparse, datetime, decimal, json, pathlib, re, sys, urllib.request

CONFIG = pathlib.Path(__file__).resolve().parent.parent / "config" / "pricing"
PRICE = re.compile(r"(_cost_|cost_per_|_cost$)")
MAPPED = ("search_context_cost_per_query",)
SKIPPED_ENTRIES = {"sample_spec"}


def plain(token):
    """A number exactly as written, without exponents or float rounding."""
    text = format(decimal.Decimal(token), "f")
    return text.rstrip("0").rstrip(".") if "." in text else text


def is_number(value):
    return isinstance(value, (str, int)) and not isinstance(value, bool) and re.fullmatch(r"-?[0-9.]+([eE][-+]?[0-9]+)?", str(value)) is not None


def convert_entry(raw, provider_field):
    entry = {"provider": raw.get(provider_field, "")}
    if raw.get("mode"):
        entry["mode"] = raw["mode"]
    for field in ("max_input_tokens", "max_output_tokens"):
        value = raw.get(field)
        if is_number(value) and not isinstance(value, bool):
            entry[field] = int(decimal.Decimal(str(value)))
    prices = {k: plain(str(v)) for k, v in raw.items() if PRICE.search(k) and k not in MAPPED and is_number(v)}
    if prices:
        entry["prices"] = dict(sorted(prices.items()))
    context = raw.get("search_context_cost_per_query")
    if isinstance(context, dict):
        entry["search_context_cost_per_query"] = {k: plain(str(v)) for k, v in sorted(context.items()) if is_number(v)}
    tiers, result_tiers = [], []
    for tier in raw.get("tiered_pricing") or []:
        # Ranges are either by prompt size, or by how many results a search asks for.
        bound = "range" if "range" in tier else "max_results_range"
        low, high = tier[bound]
        converted = {
            "from": int(decimal.Decimal(str(low))),
            "to": int(decimal.Decimal(str(high))),
            "prices": {k: plain(str(v)) for k, v in sorted(tier.items()) if k != bound and is_number(v)},
        }
        (tiers if bound == "range" else result_tiers).append(converted)
    if tiers:
        entry["tiers"] = tiers
    if result_tiers:
        entry["result_tiers"] = result_tiers
    supports = sorted(k.removeprefix("supports_") for k, v in raw.items() if k.startswith("supports_") and v is True)
    if supports:
        entry["supports"] = supports
    return entry


def convert(text, provider_field):
    # Numbers stay as written: going through a float would change prices.
    raw = json.loads(text, parse_float=str, parse_int=str)
    return {k: convert_entry(v, provider_field) for k, v in sorted(raw.items()) if k not in SKIPPED_ENTRIES and isinstance(v, dict)}


def write(catalog, path):
    # One entry per line, so a price change shows as a one-line diff.
    lines = [f"{json.dumps(k)}: {json.dumps(v, separators=(',', ':'))}" for k, v in catalog.items()]
    path.write_text("{\n" + ",\n".join(lines) + "\n}\n")


def report(old, new):
    added = sorted(set(new) - set(old))
    removed = sorted(set(old) - set(new))
    changed = 0
    for name in sorted(set(old) & set(new)):
        before, after = old[name].get("prices", {}), new[name].get("prices", {})
        for field in sorted(set(before) | set(after)):
            if before.get(field) != after.get(field):
                changed += 1
                print(f"  {name}: {field}: {before.get(field)} -> {after.get(field)}")
    print(f"{len(new)} entries; {len(added)} added, {len(removed)} removed, {changed} prices changed")
    for name in removed:
        print(f"  removed: {name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--commit", required=True, help="the upstream commit this data is from")
    parser.add_argument("--file", help="read this file instead of downloading")
    args = parser.parse_args()
    source_path = CONFIG / "catalog.source.json"
    source = json.loads(source_path.read_text())
    if args.file:
        text = pathlib.Path(args.file).read_text()
    else:
        url = f"https://raw.githubusercontent.com/{source['upstream_repository']}/{args.commit}/{source['upstream_path']}"
        text = urllib.request.urlopen(url, timeout=120).read().decode()
    new = convert(text, source["upstream_provider_field"])
    catalog_path = CONFIG / "catalog.json"
    old = json.loads(catalog_path.read_text()) if catalog_path.exists() else {}
    report(old, new)
    write(new, catalog_path)
    source.update(upstream_commit=args.commit, retrieved=datetime.date.today().isoformat())
    source_path.write_text(json.dumps(source, indent=2) + "\n")


if __name__ == "__main__":
    sys.exit(main())
