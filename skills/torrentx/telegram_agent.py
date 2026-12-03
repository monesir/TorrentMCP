"""Forward a Telegram message through the normal Antigravity CLI profile."""
import json
import os
import subprocess
import tempfile
from uuid import UUID

TOKEN_ENV = "TORRENTX_TELEGRAM_BOT_TOKEN"
MAX_OUTPUT = 16 * 1024 * 1024


class AgentError(RuntimeError):
    pass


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
