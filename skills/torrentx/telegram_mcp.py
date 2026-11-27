"""Restrict the tools advertised to an Antigravity ACP session."""
import json
from pathlib import Path
import subprocess
import sys
from threading import Lock, Thread

# These unchanged native schemas fit Legacy ACP's compact eager-tool budget.
TOOLS = frozenset(("search", "torbox_cache", "torrent_files", "provider_files", "download", "execution_status"))
METHODS = frozenset(("initialize", "ping", "tools/list", "tools/call",
                     "notifications/initialized", "notifications/cancelled"))
MAX_LINE = 16 * 1024 * 1024


def allowed(message):
    method = message.get("method")
    if method == "tools/call":
        params = message.get("params")
        if not isinstance(params, dict) or not isinstance(params.get("name"), str):
            return False
        return params["name"] in TOOLS
    return isinstance(method, str) and method in METHODS


def filter_tools(message):
    result = message.get("result")
    if isinstance(result, dict) and isinstance(result.get("tools"), list):
        result["tools"] = [tool for tool in result["tools"] if tool.get("name") in TOOLS]
    return message


def serve(exe):
    child = subprocess.Popen([str(exe), "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    lock = Lock()

    def emit(value):
        with lock:
            sys.stdout.buffer.write((json.dumps(value, ensure_ascii=False, separators=(",", ":")) + "\n").encode("utf-8"))
            sys.stdout.buffer.flush()

    def forward_requests():
        try:
            while line := sys.stdin.buffer.readline(MAX_LINE + 1):
                if len(line) > MAX_LINE:
                    break
                try:
                    message = json.loads(line)
                except ValueError:
                    continue
                if not isinstance(message, dict):
                    continue
                if allowed(message):
                    child.stdin.write(line)
                    child.stdin.flush()
                elif "id" in message:
                    emit({"jsonrpc":"2.0","id":message["id"],
                          "error":{"code":-32602,"message":"Operation unavailable in the Telegram session"}})
        except OSError:
            pass
        finally:
            child.stdin.close()

    Thread(target=forward_requests, daemon=True).start()
    try:
        while line := child.stdout.readline(MAX_LINE + 1):
            if len(line) > MAX_LINE:
                break
            emit(filter_tools(json.loads(line)))
    finally:
        if child.poll() is None:
            child.terminate()
        child.wait(timeout=5)
        child.stdout.close()
    return child.returncode


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("Usage: telegram_mcp.py PATH_TO_TORRENTX")
    raise SystemExit(serve(Path(sys.argv[1])))
