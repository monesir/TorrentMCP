"""Run the private TorrentX Telegram bridge using the Antigravity CLI."""
import argparse
from contextlib import closing
import json
import os
from pathlib import Path
import re
import sqlite3
import sys
import time
from urllib.error import HTTPError, URLError
from urllib.request import HTTPRedirectHandler, Request, build_opener

# The optional bundled Python runtime uses a restrictive ._pth file.
if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from telegram_agent import AgentError, Antigravity, TOKEN_ENV


class TelegramError(RuntimeError):
    def __init__(self, code=None, retry_after=None):
        super().__init__("Telegram Bot API request failed")
        self.code = code
        self.retry_after = retry_after


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class Telegram:
    def __init__(self, token):
        if not re.fullmatch(r"[0-9]+:[A-Za-z0-9_-]+", token):
            raise ValueError("Invalid Telegram Bot API token")
        self.url = f"https://api.telegram.org/bot{token}"
        self.opener = build_opener(NoRedirect())

    def call(self, method, payload, timeout=15):
        request = Request(f"{self.url}/{method}", data=json.dumps(payload).encode("utf-8"),
                          headers={"Content-Type": "application/json"})
        try:
            with self.opener.open(request, timeout=timeout) as reply:
                result = json.loads(reply.read(2 * 1024 * 1024 + 1))
        except HTTPError as error:
            with error:
                retry = error.headers.get("Retry-After", "")
                raise TelegramError(error.code, int(retry) if retry.isdecimal() else None) from None
        except (OSError, URLError, ValueError):
            raise TelegramError() from None
        if not isinstance(result, dict) or result.get("ok") is not True:
            raise TelegramError()
        return result.get("result")

    def updates(self, offset):
        batch = self.call("getUpdates", {"offset": offset, "timeout": 25, "limit": 10,
                                        "allowed_updates": ["message"]}, timeout=35)
        if not isinstance(batch, list):
            raise TelegramError()
        return sorted(
            (item for item in batch if isinstance(item, dict) and
             type(item.get("update_id")) is int and 0 <= item["update_id"] < 2**63 - 1),
            key=lambda item: item["update_id"],
        )

    def send(self, chat, message_id, text):
        self.call("sendMessage", {"chat_id": chat, "text": text,
                                  "reply_parameters": {"message_id": message_id, "allow_sending_without_reply": True},
                                  "link_preview_options": {"is_disabled": True}})


class Cursor:
    def __init__(self, path):
        self.path = path
        self.path.parent.mkdir(parents=True, exist_ok=True)
        with closing(self.open()) as db, db:
            db.execute("CREATE TABLE IF NOT EXISTS cursor (id INTEGER PRIMARY KEY CHECK(id = 1), "
                       "next_offset INTEGER NOT NULL, updated_at INTEGER NOT NULL)")
            db.execute("INSERT OR IGNORE INTO cursor VALUES (1, 0, 0)")
            db.execute("CREATE TABLE IF NOT EXISTS sessions "
                       "(user_id INTEGER PRIMARY KEY, session_id TEXT NOT NULL UNIQUE)")

    def open(self):
        return sqlite3.connect(self.path)

    def offset(self):
        with closing(self.open()) as db, db:
            # Telegram can choose a new update ID after an idle week. The API
            # retains updates for at most 24 hours.
            db.execute("UPDATE cursor SET next_offset = 0 WHERE updated_at < ?", (int(time.time()) - 6 * 86400,))
            return db.execute("SELECT next_offset FROM cursor WHERE id = 1").fetchone()[0]

    def claim(self, update_id, *, reset_user=None):
        # Persist before dispatch. An interrupted download must not be
        # repeated because Telegram re-delivered an unacknowledged update.
        with closing(self.open()) as db, db:
            claimed = db.execute(
                "UPDATE cursor SET next_offset = ?, updated_at = ? WHERE id = 1 AND next_offset <= ?",
                (update_id + 1, int(time.time()), update_id),
            ).rowcount == 1
            if claimed and reset_user is not None:
                db.execute("DELETE FROM sessions WHERE user_id = ?", (reset_user,))
            return claimed

    def session(self, user_id):
        with closing(self.open()) as db:
            row = db.execute("SELECT session_id FROM sessions WHERE user_id = ?", (user_id,)).fetchone()
            return row[0] if row else None

    def save_session(self, user_id, session_id):
        with closing(self.open()) as db, db:
            db.execute("INSERT INTO sessions (user_id, session_id) VALUES (?, ?)", (user_id, session_id))


def private_request(update, allowed):
    message = update.get("message")
    if not isinstance(message, dict):
        return None
    sender = message.get("from", {})
    chat = message.get("chat", {})
    if not isinstance(sender, dict) or not isinstance(chat, dict):
        return None
    sender_id, chat_id = sender.get("id"), chat.get("id")
    if (type(sender_id) is not int or sender_id not in allowed or sender.get("is_bot")
            or chat.get("type") != "private" or type(chat_id) is not int or chat_id != sender_id):
        return None
    text, message_id = message.get("text"), message.get("message_id")
    if (type(message_id) is not int or message_id <= 0 or not isinstance(text, str)
            or not text.strip() or len(text) > 4096):
        return None
    return chat_id, message_id, text


def handle(update, allowed, cursor, agent, telegram):
    request = private_request(update, allowed)
    reset = request is not None and request[2].strip() == "/new"
    if not cursor.claim(update["update_id"], reset_user=request[0] if reset else None):
        return False
    if request is None:
        return False
    chat, message_id, text = request
    if reset:
        telegram.send(chat, message_id, "تم. رسالتك الجاية بتبدأ محادثة جديدة مع Antigravity.")
        return True
    try:
        answer = agent.ask(chat, text, cursor)
    except AgentError as error:
        print(f"Antigravity: {error}", file=sys.stderr)
        answer = ("ما قدرت أتحقق من نتيجة الطلب. إذا كان تنزيلًا، تحقّق من حالته "
                  "قبل إعادة الطلب.")
    answer = re.sub(r"(?i)(?:https?://|magnet:\?)\S+", "[رابط محجوب]", answer)
    answer = re.sub(r"\b[0-9a-fA-F]{40,64}\b", "[بصمة محجوبة]", answer)
    telegram.send(chat, message_id, answer[:1800])
    return True


def listen(telegram, allowed, cursor, agent):
    while True:
        try:
            updates = telegram.updates(cursor.offset())
        except TelegramError as error:
            if error.code in (401, 403, 404, 409):
                raise
            print("تعذر استقبال رسائل تيليجرام. ستُعاد المحاولة.", file=sys.stderr)
            time.sleep(min(60, max(3, error.retry_after or 3)))
            continue
        for update in updates:
            try:
                handle(update, allowed, cursor, agent, telegram)
            except TelegramError:
                # The reply could already have reached Telegram.
                print("تعذر تأكيد إرسال الرد. طلب الإيجنت لن يتكرر.", file=sys.stderr)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agy", required=True, type=Path, help="Absolute path to the Antigravity CLI")
    parser.add_argument("--workspace", required=True, type=Path, help="Dedicated Antigravity working directory")
    parser.add_argument("--state", required=True, type=Path, help="SQLite state file for this bot")
    parser.add_argument("--user-id", required=True, action="append", type=int, help="Allowed Telegram user ID")
    parser.add_argument("--timeout", default=180, type=int, help="Agent deadline in seconds")
    parser.add_argument("--model", help="Optional Antigravity model identifier")
    args = parser.parse_args(argv)
    token = os.environ.get(TOKEN_ENV, "")
    if not token:
        parser.error(f"Set {TOKEN_ENV} in the service environment.")
    if not args.agy.is_absolute() or not args.agy.is_file() or not args.workspace.is_dir():
        parser.error("--agy must be an absolute executable path and --workspace an existing directory.")
    if any(user <= 0 for user in args.user_id) or not 15 <= args.timeout <= 900:
        parser.error("Provide positive --user-id values and a timeout in 15..900 seconds.")
    agent = Antigravity(args.agy, args.workspace.resolve(), args.timeout, args.model)
    try:
        listen(Telegram(token), set(args.user_id), Cursor(args.state), agent)
    except KeyboardInterrupt:
        return 0
    except TelegramError as error:
        print(f"Telegram rejected the polling connection (HTTP {error.code}).", file=sys.stderr)
        return 1
    except ValueError:
        print("Invalid bridge configuration.", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
