"""Antigravity ACP transport for the private Telegram bridge."""
import json
import os
from pathlib import Path
from queue import Empty, Full, Queue
import subprocess
import sys
from threading import Thread
import time
from uuid import UUID, uuid4

from telegram_mcp import TOOLS

TOKEN_ENV = "TORRENTX_TELEGRAM_BOT_TOKEN"
SERVER_NAME = "trx_telegram"
TOOL_NAMES = frozenset(f"mcp_{SERVER_NAME}_{tool}" for tool in TOOLS)
MAX_EVENT_BYTES = 2 * 1024 * 1024
FENCE = "```"
CONTEXT = """Handle the current private TorrentX Telegram message.
Use the trx_telegram MCP tools (TorrentX). You own research and release selection, and can use earlier choices in this conversation.
Honor the requested device, preferences and action. Submit downloads only when the user asks.
Use download for submission and execution_status when you have a job ID. Distinguish waiting, submitted, completed
and failed from the actual tool result. If the current request is ambiguous, ask a short question.
Return a JSON object with exactly request_id (copied from the input) and reply (plain text in the user's language).
Keep the reply concise and omit URLs, magnet hashes, private paths and keys.
Here is the current request:
"""


class AgentError(RuntimeError):
    pass


def permission_outcome(params, active_session):
    call = params.get("toolCall")
    if (active_session is not None and params.get("sessionId") == active_session
            and isinstance(call, dict) and call.get("kind") == "other" and call.get("status") == "pending"
            and isinstance(call.get("toolCallId"), str) and call["toolCallId"]
            and isinstance(call.get("name"), str) and call["name"] in TOOL_NAMES):
        options = params.get("options")
        for option in options if isinstance(options, list) else ():
            if (isinstance(option, dict) and option.get("kind") == "allow_once"
                    and isinstance(option.get("optionId"), str) and option["optionId"]):
                return {"outcome": "selected", "optionId": option["optionId"]}
    return {"outcome": "cancelled"}


class AcpClient:
    def __init__(self, exe, workspace):
        env = os.environ.copy()
        env.pop(TOKEN_ENV, None)
        self.child = subprocess.Popen(
            [str(exe), "acp", "--include-default-customizations=false"], cwd=workspace, env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        )
        self.events = Queue(maxsize=64)
        self.counter = 0
        self.reader = Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        try:
            while line := self.child.stdout.readline(MAX_EVENT_BYTES + 1):
                if len(line) > MAX_EVENT_BYTES:
                    break
                self.events.put(json.loads(line), timeout=2)
        except (OSError, ValueError, Full):
            pass
        finally:
            try:
                self.events.put(None, timeout=2)
            except Full:
                pass

    def send(self, value):
        self.child.stdin.write((json.dumps(value, ensure_ascii=False) + "\n").encode("utf-8"))
        self.child.stdin.flush()

    def rpc(self, method, params, deadline, chunks=None):
        self.counter += 1
        request_id = self.counter
        session = params.get("sessionId") if method == "session/prompt" else None
        if time.monotonic() >= deadline:
            raise AgentError("Agent deadline expired")
        self.send({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params})
        size = 0
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise AgentError("Agent deadline expired")
            try:
                event = self.events.get(timeout=remaining)
            except Empty:
                raise AgentError("Agent deadline expired") from None
            if not isinstance(event, dict):
                raise AgentError("Agent disconnected or replied with invalid JSON")
            name, event_id = event.get("method"), event.get("id")
            if name is None and type(event_id) is int and event_id == request_id:
                if "error" in event or not isinstance(event.get("result"), dict):
                    raise AgentError(f"Antigravity rejected {method}")
                return event["result"]
            payload = event.get("params")
            payload = payload if isinstance(payload, dict) else {}
            if name is not None and event_id is not None:
                reply = {"jsonrpc": "2.0", "id": event_id}
                if name == "session/request_permission":
                    reply["result"] = {"outcome": permission_outcome(payload, session)}
                else:
                    reply["error"] = {"code": -32601, "message": "Client operation not permitted"}
                self.send(reply)
            elif name == "session/update" and chunks is not None and payload.get("sessionId") == session:
                update = payload.get("update")
                if isinstance(update, dict) and update.get("sessionUpdate") == "agent_message_chunk":
                    content = update.get("content")
                    if isinstance(content, dict) and content.get("type") == "text":
                        text = content.get("text")
                        if isinstance(text, str):
                            size += len(text)
                            if size > 32000:
                                raise AgentError("Agent reply exceeded its size limit")
                            chunks.append(text)

    def close(self):
        try:
            self.child.stdin.close()
        except OSError:
            pass
        try:
            self.child.wait(timeout=2)
        except subprocess.TimeoutExpired:
            self.child.kill()
            self.child.wait(timeout=5)
        self.reader.join(timeout=3)
        self.child.stdout.close()


def parse_reply(chunks, request_id):
    answer = "".join(chunks).strip()
    if answer.startswith(FENCE) and answer.endswith(FENCE):
        opening, _, answer = answer.partition("\n")
        if opening.strip() not in (FENCE, FENCE + "json"):
            raise AgentError("Invalid agent reply")
        answer = answer[:-3].strip()
    try:
        result = json.loads(answer)
    except ValueError:
        raise AgentError("Agent did not return a current request reply") from None
    if (not isinstance(result, dict) or result.keys() != {"request_id", "reply"}
            or result["request_id"] != request_id or not isinstance(result["reply"], str)
            or not result["reply"].strip()):
        raise AgentError("Agent did not return a current request reply")
    return result["reply"].strip()


class Antigravity:
    def __init__(self, exe, trx, workspace, timeout, model=None):
        self.exe = exe
        self.trx = trx
        self.workspace = workspace
        self.timeout = timeout
        self.model = model
        self.client = None
        self.loaded_sessions = set()

    def close(self):
        client, self.client = self.client, None
        self.loaded_sessions.clear()
        if client:
            client.close()

    def ask(self, user_id, text, state):
        deadline = time.monotonic() + self.timeout
        try:
            if self.client is None:
                self.client = AcpClient(self.exe, self.workspace)
                ready = self.client.rpc("initialize", {
                    "protocolVersion": 1,
                    "clientCapabilities": {"fs": {"readTextFile": False, "writeTextFile": False}, "terminal": False},
                    "clientInfo": {"name": "torrentx-telegram", "version": "1"},
                }, deadline)
                if ready.get("protocolVersion") != 1:
                    raise AgentError("Antigravity ACP version is incompatible")
            client = self.client
            directory = self.workspace / str(user_id)
            directory.mkdir(exist_ok=True)
            settings = {"cwd": str(directory), "mcpServers": [
                {"name": SERVER_NAME, "command": sys.executable, "args": [
                    "-B", str(Path(__file__).resolve().with_name("telegram_mcp.py")), str(self.trx),
                ], "env": []},
            ]}
            session = state.session(user_id)
            if session is None:
                session = client.rpc("session/new", settings, deadline).get("sessionId")
                UUID(session)  # Antigravity uses UUIDs for its saved sessions.
                state.save_session(user_id, session)
            elif session not in self.loaded_sessions:
                client.rpc("session/resume", {"sessionId": session, **settings}, deadline)
            if session not in self.loaded_sessions:
                if self.model:
                    client.rpc("session/set_model", {"sessionId": session, "modelId": self.model}, deadline)
                client.rpc("session/set_mode", {"sessionId": session, "modeId": "default"}, deadline)
                self.loaded_sessions.add(session)
            current = str(uuid4())
            prompt = CONTEXT + json.dumps({"request_id": current, "text": text}, ensure_ascii=False)
            chunks = []
            reply = client.rpc("session/prompt", {
                "sessionId": session, "prompt": [{"type": "text", "text": prompt}],
            }, deadline, chunks)
            if reply.get("stopReason") != "end_turn":
                raise AgentError("Antigravity did not finish the current turn")
            return parse_reply(chunks, current)
        except (AgentError, OSError, ValueError, AttributeError, subprocess.SubprocessError) as error:
            try:
                self.close()
            except (OSError, subprocess.SubprocessError):
                pass
            # An MCP tool may already have submitted a download. Never replay a failed prompt.
            if isinstance(error, AgentError):
                raise
            raise AgentError("Antigravity ACP did not confirm the current request") from None
