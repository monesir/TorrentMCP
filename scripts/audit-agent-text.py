"""Inventory tracked documentation and propose claim classes for human review."""

import argparse
import csv
import re
import subprocess
import sys
from pathlib import PurePosixPath


RULE_NAMES = {"agents.md", "agents.override.md", "claude.md", "gemini.md",
              ".cursorrules", ".windsurfrules", "copilot-instructions.md"}
AGENT_DOCS = {"agent-contract.md", "agent-workflow.md", "mcp.md", "mcp.en.md",
              "torrent-workflow.md", "media-inspection.md", "media-comparison.md",
              "debrid-providers.md", "native-subtitle-shift.md", "daemon.md"}
DOC_EXTENSIONS = {".md", ".mdc", ".rst"}
RUNTIME_INSTRUCTION_FILES = {"src/mcp.rs"}
JUDGMENT = re.compile(
    r"prefer|choose|ambigui|uncertain|interpret|judg|when useful|when needed|"
    r"trade.off|only when asked|sufficient evidence|اختر|غير مؤكد|أفضل|عند الحاجة|يفضّل",
    re.I,
)
ENFORCEABLE = re.compile(
    r"must|never|always|required|validat|reject|at most|maximum|minimum|"
    r"only accept|must not|يجب|حد أقصى|يرفض|يفرض|إلزامي|الحد",
    re.I,
)
CODE_SHAPE = re.compile(r"`[\w./:-]+`|\b(?:schema|enum|property|returns?)\b|المخطط|الاستجابة", re.I)


def git(*args):
    return subprocess.check_output(["git", *args])


def scope(path):
    name = PurePosixPath(path).name.lower()
    if path.startswith(("skills/", ".cursor/rules/", ".agents/skills/", ".claude/")) or name in RULE_NAMES:
        return "agent"
    if path.startswith("docs/") and name in AGENT_DOCS:
        return "mixed"
    return "human_or_historical"


def is_document(path):
    file = PurePosixPath(path)
    return file.suffix.lower() in DOC_EXTENSIONS or file.name.lower() in RULE_NAMES


def claims(text):
    fenced = False
    pending = []
    start = 0
    for number, line in enumerate(text.splitlines(), 1):
        if line.lstrip().startswith(("```", "~~~")):
            if pending:
                yield start, number - 1, " ".join(pending)
                pending = []
            fenced = not fenced
            continue
        if fenced:
            continue
        line = line.strip()
        separate = not line or line.startswith(("#", "---")) or re.match(r"(?:[-*]|\d+\.)\s", line)
        if separate and pending:
            yield start, number - 1, " ".join(pending)
            pending = []
        if line and not line.startswith(("#", "---")):
            if not pending:
                start = number
            pending.append(line)
    if pending:
        yield start, number, " ".join(pending)


def classify(claim):
    if JUDGMENT.search(claim):
        return "judgment_candidate"
    if ENFORCEABLE.search(claim):
        return "mechanically_enforceable_candidate"
    if CODE_SHAPE.search(claim):
        return "restates_code_candidate"
    return "judgment_candidate"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("ref", help="Git ref for an immutable documentation snapshot")
    args = parser.parse_args()
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    output = csv.writer(sys.stdout, delimiter="\t", lineterminator="\n")
    output.writerow(["path", "bytes", "scope", "first_line", "last_line", "triage"])
    for entry in git("ls-tree", "-r", "-z", args.ref).split(b"\0"):
        if not entry:
            continue
        header, raw_path = entry.split(b"\t", 1)
        path = raw_path.decode()
        if not is_document(path) and path not in RUNTIME_INSTRUCTION_FILES:
            continue
        blob = header.split()[-1].decode()
        data = git("cat-file", "blob", blob)
        runtime = path in RUNTIME_INSTRUCTION_FILES
        audience = "runtime_agent" if runtime else scope(path)
        output.writerow([path, len(data), audience, "", "", "file"])
        if runtime:
            active = False
            for number, line in enumerate(data.decode().splitlines(), 1):
                if line.startswith("const INSTRUCTIONS:"):
                    active = True
                if active and line.strip():
                    output.writerow([path, len(data), audience, number, number, classify(line)])
                if active and line.rstrip().endswith('";'):
                    break
            continue
        for start, end, text in claims(data.decode("utf-8", errors="replace")):
            output.writerow([path, len(data), audience, start, end, classify(text)])


if __name__ == "__main__":
    main()
