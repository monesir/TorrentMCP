"""JSON execution entry point. Research and release selection belong to the agent."""
import argparse
import contextlib
import json
import os
import sys
from pathlib import Path
from execution import execute, FIELDS

MAX_REQUEST_BYTES = 16 * 1024 * 1024


def execute_user_action(text, debrid_mode="auto", allow_upscale=False):
    """Compatibility adapter for the existing GUI/bots, never a prose intent parser."""
    try:
        request = json.loads(text)
    except (ValueError, TypeError):
        result = {"schema_version": 1, "operation": None, "state": "needs_agent_decision",
                  "message": "Research and select the release with torrentx tools, then supply one explicit JSON execution request.",
                  "operations": list(FIELDS)}
    else:
        with contextlib.redirect_stdout(sys.stderr):
            result = execute(request)
    return True, json.dumps(result, ensure_ascii=False)


def query_ollama(prompt):
    """Legacy bot import: the executor does not infer actions or issue chat claims."""
    return execute_user_action(prompt)[1]


def run_chat_gui():
    """Optional UI/bot clients use the same contract as a shell agent."""
    import threading
    import tkinter as tk
    from tkinter import scrolledtext
    root = tk.Tk()
    root.title("TorrentX — JSON execution")
    root.geometry("780x650")
    tk.Label(root, text="Paste one agent-selected JSON request. Search and inspection stay with torrentx.", wraplength=740).pack(pady=10)
    request_box = scrolledtext.ScrolledText(root, height=13)
    request_box.pack(fill="both", expand=True, padx=12)
    request_box.insert("1.0", json.dumps({"schema_version": 1, "operation": "status", "job_id": "replace-with-returned-job-id"}, indent=2))
    result_box = scrolledtext.ScrolledText(root, height=13, state="disabled")
    result_box.pack(fill="both", expand=True, padx=12, pady=10)
    def completed(text):
        result_box.configure(state="normal")
        result_box.delete("1.0", tk.END)
        result_box.insert(tk.END, text)
        result_box.configure(state="disabled")
        button.configure(state="normal")
    def run():
        payload = request_box.get("1.0", tk.END)
        button.configure(state="disabled")
        def worker():
            result = execute_user_action(payload)[1]
            root.after(0, completed, result)
        threading.Thread(target=worker, daemon=True).start()
    button = tk.Button(root, text="Execute this operation", command=run)
    button.pack(pady=8)
    root.mainloop()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("operation", nargs="?", choices=list(FIELDS))
    parser.add_argument("--request", default="-", help="UTF-8 JSON path, or - for stdin (default)")
    parser.add_argument("--gui", "-g", action="store_true")
    args = parser.parse_args(argv)
    if args.gui:
        run_chat_gui()
        return 0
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
        # The Rust bridge passes elapsed native preflight time via its private
        # process environment. External JSON fields and standalone callers are unchanged.
        prior_ms = os.environ.get("TORRENTX_BRIDGE_PRIOR_SYNC_MS", "")
        prior_seconds = min(int(prior_ms), 600000) / 1000 if prior_ms.isascii() and prior_ms.isdigit() and len(prior_ms) <= 6 else 0
        with contextlib.redirect_stdout(sys.stderr):
            result = execute(request, prior_sync_seconds=prior_seconds)
    except Exception as error:
        result = {"schema_version": 1, "operation": args.operation, "state": "failed",
                  "error": {"code": type(error).__name__, "message": str(error) if isinstance(error, (ValueError, OSError)) else type(error).__name__}}
    print(json.dumps(result, ensure_ascii=False))
    return 1 if result["state"] == "failed" else 3 if result["state"] == "partial" else 0


if __name__ == "__main__":
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")
    raise SystemExit(main())
