"""Forward Telegram messages through an operator-selected agent profile."""
import json
import os
import re
import sqlite3
import subprocess
import tempfile
from uuid import UUID

TOKEN_ENV = "TORRENTX_TELEGRAM_BOT_TOKEN"
MAX_OUTPUT = 16 * 1024 * 1024


class AgentError(RuntimeError):
    pass


HARNESSES = ("antigravity", "codex", "claude", "opencode", "deepseek", "runner")
SESSION_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,127}")


class CliHarness:
    """Run an operator-configured headless client without changing its policy."""

    def __init__(self, kind, exe, workspace, timeout, model=None):
        self.kind, self.exe, self.workspace = kind, exe, workspace
        self.timeout, self.model = timeout, model
        self.scope = json.dumps([kind, str(exe), str(workspace), model], separators=(",", ":"))

    def command(self, text, session):
        model = ["--model", self.model] if self.model else []
        if self.kind == "codex":
            resume = ["resume", session] if session else []
            return ["exec", *resume, "--json", "--skip-git-repo-check", *model, "-"], text
        if self.kind == "claude":
            resume = ["--resume", session] if session else []
            return ["-p", "--output-format", "json", *model, *resume], text
        if self.kind == "opencode":
            resume = ["--session", session] if session else []
            return ["run", "--format", "json", *model, *resume, "--", text], ""
        if self.kind == "deepseek":
            resume = ["--session-id", session] if session else []
            return ["--profile", "headless", "--json", *resume, "-"], text
        return [], json.dumps({"version": 1, "prompt": text, "session_id": session,
                               "model": self.model}, ensure_ascii=False) + "\n"

    def decode(self, output):
        events = [json.loads(line) for line in output if line.strip()]
        if self.kind == "codex":
            if not any(e.get("type") == "turn.completed" for e in events) or any(
                e.get("type") in {"turn.failed", "error"} for e in events
            ):
                raise AgentError("Codex turn did not complete")
            session, = {e["thread_id"] for e in events if e.get("type") == "thread.started"}
            parts = [e["item"]["text"] for e in events if e.get("type") == "item.completed"
                     and e["item"].get("type") == "agent_message"]
            return session, "\n\n".join(parts)
        if self.kind == "opencode":
            if any(e.get("type") == "error" for e in events):
                raise AgentError("OpenCode turn did not complete")
            session, = {e["sessionID"] for e in events if e.get("sessionID")}
            parts = [e["part"]["text"] for e in events if e.get("type") == "text"]
            return session, "\n\n".join(parts)
        if self.kind == "deepseek":
            opening, = (event for event in events if event.get("type") == "session")
            final = events[-1]
            if (final.get("type") != "final" or (final.get("reason") or {}).get("kind") != "completed"
                    or final["sessionId"] != opening["sessionId"]
                    or any(event.get("type") == "error" for event in events)):
                raise AgentError("DeepSeek turn did not complete")
            return final["sessionId"], final["text"]
        result, = events
        if self.kind == "claude":
            if result.get("type") != "result" or result.get("subtype") != "success" or result.get("is_error"):
                raise AgentError("Claude turn did not complete")
            return result["session_id"], result["result"]
        if result.get("version") != 1 or result.get("status") != "completed":
            raise AgentError("Runner turn did not complete")
        return result["session_id"], result["reply"]

    def ask(self, user_id, text, state):
        directory = self.workspace / str(user_id)
        env = os.environ.copy()
        env.pop(TOKEN_ENV, None)
        env.pop("TORRENTX_TMDB_TOKEN", None)
        try:
            session = state.session(user_id, self.scope)
            if session and not SESSION_ID.fullmatch(session):
                raise AgentError("Invalid saved session")
            args, wire = self.command(text, session)
            directory.mkdir(exist_ok=True)
            with tempfile.TemporaryFile() as output:
                run = subprocess.run([str(self.exe), *args], input=wire.encode("utf-8"), cwd=directory,
                                     stdout=output, stderr=subprocess.DEVNULL, env=env, timeout=self.timeout)
                if run.returncode or output.tell() > MAX_OUTPUT:
                    raise AgentError("Harness did not complete the current turn")
                output.seek(0)
                returned, reply = self.decode(output)
                if not SESSION_ID.fullmatch(returned) or (session and returned != session):
                    raise AgentError("Harness returned a different session")
                if not isinstance(reply, str) or not reply.strip():
                    raise AgentError("Harness returned no answer")
                if not session:
                    state.save_session(user_id, returned, self.scope)
                return reply.strip()
        except (OSError, KeyError, ValueError, AttributeError, TypeError, sqlite3.Error, subprocess.SubprocessError):
            raise AgentError("Harness could not confirm the current turn") from None


class Antigravity:
    def __init__(self, exe, workspace, timeout, model=None):
        self.exe = exe
        self.workspace = workspace
        self.timeout = timeout
        self.model = model

    def ask(self, user_id, text, state):
        directory = self.workspace / str(user_id)
        session = state.session(user_id)
        command = [
            str(self.exe), "--input-format", "stream-json", "--output-format", "stream-json",
            "--print-timeout", f"{self.timeout}s",
            # Telegram cannot approve interactive prompts. Authorize the
            # registered trx server for this process using the native policy.
            "--settings", json.dumps({"permissions": {"allow": ["mcp(trx/*)"]}}),
        ]
        if self.model:
            command += ["--model", self.model]
        if session:
            command += ["--conversation", session]
        wire = json.dumps({"event": "user", "message": {"content": text}}, ensure_ascii=False)
        env = os.environ.copy()
        env.pop(TOKEN_ENV, None)
        try:
            directory.mkdir(exist_ok=True)
            with tempfile.TemporaryFile() as output:
                run = subprocess.run(command, input=(wire + "\n").encode("utf-8"), cwd=directory,
                                     env=env, stdout=output, stderr=subprocess.DEVNULL,
                                     timeout=self.timeout + 15)
                if run.returncode or output.tell() > MAX_OUTPUT:
                    raise AgentError("Antigravity did not complete the current turn")
                output.seek(0)
                replies = []
                for line in output:
                    if not line.strip():
                        continue
                    event = json.loads(line)
                    if event.get("event") == "result":
                        replies.append(event["result"])
                if len(replies) != 1 or replies[0].get("status") != "SUCCESS":
                    raise AgentError("Antigravity did not complete the current turn")
                result = replies[0]
                saved = str(UUID(result["conversation_id"]))
                if session and saved != session:
                    raise AgentError("Antigravity returned a different conversation")
                if not session:
                    state.save_session(user_id, saved)
                reply = result.get("response")
                if not isinstance(reply, str) or not reply.strip():
                    raise AgentError("Antigravity returned an empty answer")
                return reply.strip()
        except (OSError, KeyError, ValueError, AttributeError, TypeError, subprocess.SubprocessError):
            raise AgentError("Antigravity could not confirm the current turn") from None
