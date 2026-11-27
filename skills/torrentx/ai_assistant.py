"""JSON execution entry point. Research and release selection belong to the agent."""
import argparse
import contextlib
import json
import sys
from pathlib import Path
from execution import execute, FIELDS

MAX_REQUEST_BYTES = 16 * 1024 * 1024


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("operation", nargs="?", choices=list(FIELDS))
    parser.add_argument("--request", default="-", help="UTF-8 JSON path, or - for stdin (default)")
    args = parser.parse_args(argv)
    try:
        if args.request == "-":
            if sys.stdin.isatty():
                parser.print_help()
                return 2
            raw = sys.stdin.buffer.read(MAX_REQUEST_BYTES + 1)
        else:
            with Path(args.request).open("rb") as source:
                raw = source.read(MAX_REQUEST_BYTES + 1)
        if len(raw) > MAX_REQUEST_BYTES:
            raise ValueError("Request exceeds 16 MiB")
        request = json.loads(raw.decode("utf-8-sig"))
        if args.operation:
            if not isinstance(request, dict) or request.get("operation", args.operation) != args.operation:
                raise ValueError("CLI operation conflicts with request.operation")
            request["operation"] = args.operation
        with contextlib.redirect_stdout(sys.stderr):
            result = execute(request)
    except Exception as error:
        result = {"schema_version": 1, "operation": args.operation, "state": "failed",
                  "error": {"code": type(error).__name__, "message": str(error) if isinstance(error, (ValueError, OSError)) else type(error).__name__}}
    print(json.dumps(result, ensure_ascii=False))
    return 1 if result["state"] == "failed" else 3 if result["state"] == "partial" else 0


if __name__ == "__main__":
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")
    raise SystemExit(main())
