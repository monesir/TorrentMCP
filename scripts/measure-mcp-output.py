"""Measure identical saved MCP response bodies with explicit reference tokenizers.

Run on ssh pc (where tiktoken is installed):
  python scripts/measure-mcp-output.py --before DIR --after DIR --output report.json
Snapshots come from the ignored mcp output snapshot test, not a second search.
This measures one visible text body, not billed tokens or hidden client context.
"""
import argparse
import hashlib
import json
from pathlib import Path

import tiktoken


def measure(before: Path, after: Path) -> dict:
    encodings = {name: tiktoken.get_encoding(name) for name in ("o200k_base", "cl100k_base")}
    names = sorted(path.name for path in before.glob("*.json"))
    if not names or set(names) != {path.name for path in after.glob("*.json")}:
        raise ValueError("Before/after must have the same nonempty snapshot set")
    rows = []
    for name in names:
        texts = {}
        for label, directory in (("before", before), ("after", after)):
            value = json.loads((directory / name).read_text(encoding="utf-8-sig"))
            texts[label] = json.dumps(value, ensure_ascii=False, separators=(",", ":"))
        row = {"tool": Path(name).stem}
        for label, text in texts.items():
            row[label] = {
                "utf8_bytes": len(text.encode("utf-8")),
                "sha256": hashlib.sha256(text.encode("utf-8")).hexdigest(),
                "tokens": {key: len(encoding.encode(text, disallowed_special=())) for key, encoding in encodings.items()},
            }
        row["reduction_percent"] = {
            key: round(100 * (1 - row["after"]["tokens"][key] / row["before"]["tokens"][key]), 2)
            for key in encodings
        }
        rows.append(row)
    return {
        "measurement": "One compact JSON text body from identical saved input; not provider billing",
        "tiktoken_version": tiktoken.__version__,
        "encodings": list(encodings),
        "cases": rows,
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--after", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    report = measure(args.before, args.after)
    args.output.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    for case in report["cases"]:
        name = "o200k_base"
        print(f'{case["tool"]}: {case["before"]["tokens"][name]} -> '
              f'{case["after"]["tokens"][name]} tokens ({case["reduction_percent"][name]}% reduction)')
