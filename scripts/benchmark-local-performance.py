import argparse
import json
from pathlib import Path
import statistics
import subprocess

parser = argparse.ArgumentParser(description="Compare two release-analysis binaries on identical data.")
parser.add_argument("--before", type=Path, required=True)
parser.add_argument("--after", type=Path, required=True)
parser.add_argument("--output", type=Path, required=True)
parser.add_argument("--modes", nargs="+", default=("strict", "unrestricted"))
options = parser.parse_args()
programs = (options.before.resolve(), options.after.resolve())
evidence = {}
for mode in options.modes:
    raw = {"before": [], "after": []}
    identities = set()
    for pair in range(6):
        for index in ((0, 1) if pair % 2 == 0 else (1, 0)):
            result = json.loads(subprocess.check_output([str(programs[index]), mode, "12"], timeout=60))
            identities.add((result["rows"], result["sha256"]))
            raw[("before", "after")[index]].append(result["nanos"])
    if len(identities) != 1:
        raise RuntimeError(f"{mode} produced different results: {identities}")
    before, after = (statistics.median(n / 1e6 for batch in raw[label] for n in batch)
                     for label in ("before", "after"))
    rows, digest = identities.pop()
    evidence[mode] = {
        "rows": rows, "full_report_sha256": digest, "before_ms": before, "after_ms": after,
        "reduction_percent": 100 * (1 - after / before), "samples_nanos": raw,
    }
with options.output.open("x", encoding="utf-8") as stream:
    json.dump(evidence, stream, indent=2)
print(json.dumps({mode: {key: item for key, item in result.items() if key != "samples_nanos"}
                  for mode, result in evidence.items()}, indent=2))
