"""Publish verified music catalog samples from the Windows download audit."""

import argparse
import json
import re
import unicodedata
from pathlib import Path


BACKENDS = {
    "internet_archive", "wikimedia_commons", "ncstate_omeka",
    "scene_archive", "open_music_archive", "incompetech",
}
IDENTIFIER = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,99}\Z")
SHA256 = re.compile(r"[a-f0-9]{64}\Z")


def label_key(name):
    return "".join(c for c in unicodedata.normalize("NFKC", name.casefold()) if c.isalnum())


def verified_catalog(row):
    sample = row.get("verified_sample") or {}
    return (
        IDENTIFIER.fullmatch(row.get("id", ""))
        and row.get("backend") in BACKENDS
        and row.get("scope") in {"arabic", "general"}
        and label_key(row.get("name", ""))
        and bool(sample.get("item"))
        and bool(sample.get("file"))
        and type(sample.get("bytes")) is int
        and sample["bytes"] > 0
        and SHA256.fullmatch(sample.get("sha256", ""))
    )


def read_rows(path):
    raw = path.read_text(encoding="utf-8-sig")
    if path.suffix.lower() == ".jsonl":
        return [json.loads(line) for line in raw.splitlines() if line.strip()]
    data = json.loads(raw)
    return data if isinstance(data, list) else [data]


def combine(rows):
    by_id = {}
    labels = set()
    payloads = set()
    for row in rows:
        if not verified_catalog(row):
            raise ValueError(f"Catalog {row.get('id')} has no valid verification sample")
        key = row["id"].casefold()
        name = label_key(row["name"])
        fingerprint = row["verified_sample"]["sha256"]
        if key in by_id or name in labels or fingerprint in payloads:
            continue
        by_id[key] = row
        labels.add(name)
        payloads.add(fingerprint)
    return sorted(by_id.values(), key=lambda row: (row["scope"] != "arabic", row["name"].casefold()))


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--registry", type=Path, required=True)
    cli.add_argument("--minimum", type=int, default=300)
    cli.add_argument("evidence", type=Path, nargs="+")
    args = cli.parse_args()
    current = read_rows(args.registry) if args.registry.exists() else []
    candidates = [row for path in args.evidence for row in read_rows(path)]
    try:
        catalogs = combine(current + candidates)
    except ValueError as error:
        cli.exit(2, f"{error}\n")
    total = len(catalogs)
    arabic = sum(row["scope"] == "arabic" for row in catalogs)
    print(json.dumps({"verified": total, "arabic": arabic, "minimum": args.minimum}))
    if total < args.minimum:
        return 1
    temporary = args.registry.with_suffix(".audit-import.tmp")
    with temporary.open("x", encoding="utf-8") as output:
        output.write(json.dumps(catalogs, ensure_ascii=False, indent=2) + "\n")
    temporary.replace(args.registry)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
