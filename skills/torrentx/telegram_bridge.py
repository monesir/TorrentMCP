"""Run the private TorrentX Telegram bridge using the Antigravity CLI."""
import argparse
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import re
import sqlite3
import sys
from threading import Event, Thread, local
import time
from urllib.parse import urlsplit
from urllib.error import HTTPError, URLError
from urllib.request import HTTPRedirectHandler, Request, build_opener

# The optional bundled Python runtime uses a restrictive ._pth file.
if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from telegram_agent import AgentError, Antigravity, TOKEN_ENV
from telegram_inbox import Inbox, InboxInUse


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
        self.openers = local()

    def call(self, method, payload, timeout=15):
        request = Request(f"{self.url}/{method}", data=json.dumps(payload).encode("utf-8"),
                          headers={"Content-Type": "application/json"})
        if not hasattr(self.openers, "opener"):
            self.openers.opener = build_opener(NoRedirect())
        try:
            with self.openers.opener.open(request, timeout=timeout) as reply:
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
                                        "allowed_updates": ["message", "callback_query"]}, timeout=35)
        if not isinstance(batch, list):
            raise TelegramError()
        return sorted(
            (item for item in batch if isinstance(item, dict) and
             type(item.get("update_id")) is int and 0 <= item["update_id"] < 2**63 - 1),
            key=lambda item: item["update_id"],
        )

    def send(self, chat, message_id, text, *, approve=None, downloads_url=None):
        payload = {"chat_id": chat, "text": text,
                   "reply_parameters": {"message_id": message_id, "allow_sending_without_reply": True},
                   "link_preview_options": {"is_disabled": True}}
        if approve is not None:
            payload["reply_markup"] = {"inline_keyboard":[[{"text":"موافقة", "callback_data":f"link_{approve}"}]]}
        elif downloads_url is not None:
            payload["reply_markup"] = {"inline_keyboard":[[{"text":"افتح تنزيلاتي", "web_app":{"url":downloads_url}}]]}
        self.call("sendMessage", payload)

    def acknowledge_link(self, callback, text):
        self.call("answerCallbackQuery", {"callback_query_id":callback, "text":text, "show_alert":True})


class PairingGateway:
    def __init__(self, origin, token):
        url = urlsplit(origin)
        if (url.scheme != "https" or not url.hostname or url.username is not None
                or url.password is not None or url.path or url.query or url.fragment):
            raise ValueError("Pairing gateway must be an HTTPS origin")
        self.origin = origin
        self.key = hashlib.sha256(("torrentx-telegram-link-v1:" + token).encode("ascii")).hexdigest()
        self.opener = build_opener(NoRedirect())

    def link(self, action, identifier, user):
        request = Request(f"{self.origin}/bot/link/{action}",
                          data=json.dumps({"id":identifier, "owner":user}).encode("ascii"),
                          headers={"Content-Type":"application/json", "Authorization":f"Bearer {self.key}"})
        try:
            with self.opener.open(request, timeout=8) as response:
                result = json.loads(response.read(4096))
            if isinstance(result, dict):
                return 200, result
        except HTTPError as error:
            with error:
                return (error.code if error.code in (404, 409) else 503), {}
        except (OSError, ValueError):
            pass
        return 503, {}


class Cursor:
    def __init__(self, path):
        self.path = path
        self.path.parent.mkdir(parents=True, exist_ok=True)
        with closing(self.open()) as db, db:
            db.execute("PRAGMA journal_mode=WAL")
            db.execute("CREATE TABLE IF NOT EXISTS cursor (id INTEGER PRIMARY KEY CHECK(id = 1), "
                       "next_offset INTEGER NOT NULL, updated_at INTEGER NOT NULL)")
            db.execute("INSERT OR IGNORE INTO cursor VALUES (1, 0, 0)")
            db.execute("CREATE TABLE IF NOT EXISTS sessions "
                       "(user_id INTEGER PRIMARY KEY, session_id TEXT NOT NULL UNIQUE)")

    def open(self):
        return sqlite3.connect(self.path)

    def offset(self):
        with closing(self.open()) as db:
            # Telegram can choose a new update ID after an idle week. The API
            # retains updates for at most 24 hours.
            return db.execute("SELECT CASE WHEN updated_at<? THEN 0 ELSE next_offset END FROM cursor WHERE id=1",
                              (int(time.time()) - 6 * 86400,)).fetchone()[0]

    def claim_in(self, db, update_id, now):
        return db.execute(
            "UPDATE cursor SET next_offset=?, updated_at=? WHERE id=1 AND (next_offset<=? OR updated_at<?)",
            (update_id + 1, now, update_id, now - 6 * 86400),
        ).rowcount == 1

    def claim(self, update_id, *, reset_user=None):
        with closing(self.open()) as db, db:
            claimed = self.claim_in(db, update_id, int(time.time()))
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


def private_request(update, allowed=None):
    message = update.get("message")
    if not isinstance(message, dict):
        return None
    sender = message.get("from", {})
    chat = message.get("chat", {})
    if not isinstance(sender, dict) or not isinstance(chat, dict):
        return None
    sender_id, chat_id = sender.get("id"), chat.get("id")
    if (type(sender_id) is not int or sender_id <= 0 or (allowed is not None and sender_id not in allowed)
            or sender.get("is_bot")
            or chat.get("type") != "private" or type(chat_id) is not int or chat_id != sender_id):
        return None
    text, message_id = message.get("text"), message.get("message_id")
    if (type(message_id) is not int or message_id <= 0 or not isinstance(text, str)
            or not text.strip() or len(text) > 4096):
        return None
    return chat_id, message_id, text


def pairing_callback(update):
    callback = update.get("callback_query")
    if not isinstance(callback, dict):
        return None
    data, identifier = callback.get("data"), callback.get("id")
    match = re.fullmatch(r"link_([a-zA-Z0-9_-]{32})", data) if isinstance(data, str) else None
    if not match or not isinstance(identifier, str) or not identifier:
        return None
    sender, message = callback.get("from"), callback.get("message")
    if not isinstance(sender, dict) or not isinstance(message, dict):
        return None
    chat, user = message.get("chat"), sender.get("id")
    if (type(user) is not int or user <= 0 or sender.get("is_bot")
            or not isinstance(chat, dict) or chat.get("type") != "private" or chat.get("id") != user):
        return None
    return identifier, match[1], user


def handle(update, allowed, cursor, agent, telegram, pairing=None, work=None):
    request = private_request(update)
    match = re.fullmatch(r"/start link_([a-zA-Z0-9_-]{32})", request[2]) if request else None
    callback = pairing_callback(update)
    downloads = pairing is not None and request is not None and request[2].strip() == "/downloads"
    if request is not None and request[0] not in allowed and match is None and not downloads:
        request = None
    command = request[2].strip() if request else ""
    reset = command == "/new"
    control = work is not None and command in ("/status", "/cancel", "/help")
    if work is not None and request is not None and match is None and not downloads and not control:
        chat, message_id, text = request
        accepted = work.submit(update["update_id"], chat, message_id, text)
        if accepted == "full":
            telegram.send(chat, message_id, "طابورك ممتلئ. استخدم /status، أو /cancel لإلغاء آخر طلب منتظر.")
        return accepted != "duplicate"
    if not cursor.claim(update["update_id"], reset_user=request[0] if reset else None):
        return False
    if pairing is not None and callback is not None:
        identifier, link, user = callback
        code, result = pairing.link("approve", link, user)
        message = ("تمت الموافقة. سيظهر الجهاز في تطبيق TorrentX." if code == 200 and result.get("approved")
                   else "حسابك وصل للحد الأقصى من الأجهزة." if code == 409
                   else "انتهى الطلب. ابدأ ربطًا جديدًا من جهازك." if code == 404
                   else "تعذر الاتصال الآن. اضغط موافقة مرة أخرى.")
        telegram.acknowledge_link(identifier, message)
        return True
    if match is not None:
        if pairing is None:
            return False
        chat, message_id, _ = request
        code, result = pairing.link("preview", match[1], chat)
        name = result.get("name")
        if code == 200 and isinstance(name, str) and result.get("approved"):
            telegram.send(chat, message_id, "سبق أن وافقت على ربط هذا الجهاز.")
        elif code == 200 and isinstance(name, str):
            telegram.send(chat, message_id, f"تبي تربط جهاز «{name}» بحسابك؟ إذا بدأت الطلب من هذا الجهاز، اضغط موافقة.",
                          approve=match[1])
        elif code == 404:
            telegram.send(chat, message_id, "انتهى طلب الربط. ابدأ ربطًا جديدًا من جهازك.")
        else:
            telegram.send(chat, message_id, "تعذر الاتصال بالبوابة. افتح رابط الربط مرة أخرى.")
        return True
    if request is None:
        return False
    chat, message_id, text = request
    if downloads:
        telegram.send(chat, message_id, "افتح سجل التنزيلات واختر الجهاز اللي تبي تتابع عليه.",
                      downloads_url=pairing.origin + "/?view=downloads")
        return True
    if control:
        reply = control_reply(work.inbox, chat, command)
        telegram.send(chat, message_id, reply)
        return True
    reply_to_request(agent, cursor, telegram, chat, message_id, text)
    return True


def control_reply(inbox, chat, command):
    if command == "/help":
        return ("أرسل طلبك في الخاص للإيجنت. /status يعرض الطابور، و/cancel يلغي آخر طلب منتظر، "
                "و/new يبدأ محادثة جديدة بعد الطلبات السابقة. افتح الميني آب من قائمة البوت.")
    if command == "/cancel":
        return ("ألغيت آخر طلب منتظر." if inbox.cancel_latest(chat)
                else "ما فيه طلب منتظر. الطلب الجاري يستمر.")
    queued, running, last = inbox.status(chat)
    states = {"done":"انتهى ووصل الرد إلى تيليجرام", "cancelled":"أُلغي قبل التنفيذ",
              "expired":"انتهت مهلته قبل التنفيذ", "uncertain":"النتيجة غير مؤكدة",
              "reply_unconfirmed":"تعذّر تأكيد وصول الرد"}
    text = f"قيد التنفيذ: {running} · في الانتظار: {queued}"
    if last in states:
        text += f"\nآخر نتيجة: {states[last]}."
    return text


def reply_to_request(agent, cursor, telegram, chat, message_id, text):
    if text.strip() == "/new":
        telegram.send(chat, message_id, "تم. رسالتك الجاية بتبدأ محادثة جديدة مع Antigravity.")
        return "done"
    state = "done"
    try:
        answer = agent.ask(chat, text, cursor)
    except AgentError as error:
        print(f"Antigravity: {error}", file=sys.stderr)
        answer = ("ما قدرت أتحقق من نتيجة الطلب. إذا كان تنزيلًا، تحقّق من حالته "
                  "قبل إعادة الطلب.")
        state = "uncertain"
    answer = re.sub(r"(?i)(?:https?://|magnet:\?)\S+", "[رابط محجوب]", answer)
    answer = re.sub(r"\b[0-9a-fA-F]{40,64}\b", "[بصمة محجوبة]", answer)
    for part in reply_parts(answer):
        telegram.send(chat, message_id, part)
    return state


def reply_parts(text):
    limit = 1800  # At most 3600 UTF-16 units, including non-BMP characters.
    suffix = "\n\nالرد أطول من حد العرض. اطلب من الإيجنت متابعة الرد إذا احتجت."
    for _ in range(3):
        if len(text) <= limit:
            yield text
            return
        split = max(text.rfind("\n", 0, limit + 1), text.rfind(" ", 0, limit + 1))
        if split < limit // 2:
            split = limit
        yield text[:split]
        text = text[split:].lstrip()
    yield text if len(text) <= limit else text[:limit - len(suffix)].rstrip() + suffix


class AgentWorker:
    def __init__(self, inbox, allowed, cursor, agent, telegram):
        self.inbox = inbox
        self.allowed = allowed
        self.cursor = cursor
        self.agent = agent
        self.telegram = telegram
        self.wake = Event()
        self.stop = Event()
        self.thread = Thread(target=self.run, name="torrentx-telegram-agent")

    def submit(self, update, user, message, text):
        accepted = self.inbox.enqueue(update, user, message, text)
        if accepted == "queued":
            self.wake.set()
        return accepted

    def run(self):
        while True:
            self.wake.clear()
            if self.stop.is_set():
                return
            request = self.inbox.take(self.allowed)
            if request is None:
                self.wake.wait()
                continue
            if not request:
                continue
            identifier, chat, message_id, text = request
            state = "uncertain"
            try:
                state = reply_to_request(self.agent, self.cursor, self.telegram, chat, message_id, text)
            except TelegramError:
                state = "reply_unconfirmed"
                print("تعذّر تأكيد إرسال الرد. طلب الإيجنت لن يتكرر.", file=sys.stderr)
            except Exception as error:
                print(f"Agent request outcome unknown ({type(error).__name__})", file=sys.stderr)
                try:
                    self.telegram.send(chat, message_id, "تعذّر تأكيد نتيجة الطلب. تحقّق من /status قبل إعادة إرساله.")
                except TelegramError:
                    state = "reply_unconfirmed"
            finally:
                self.inbox.finish(identifier, state)

    def close(self):
        self.stop.set()
        self.wake.set()
        self.thread.join()


def listen(telegram, allowed, cursor, agent, pairing=None):
    inbox = Inbox(cursor)
    with inbox.listen_lock():
        inbox.recover()
        work = AgentWorker(inbox, allowed, cursor, agent, telegram)
        work.thread.start()
        try:
            while work.thread.is_alive():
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
                        handle(update, allowed, cursor, agent, telegram, pairing, work)
                    except TelegramError:
                        print("تعذر تأكيد إرسال الرد. طلب الإيجنت لن يتكرر.", file=sys.stderr)
            raise RuntimeError("Telegram agent worker stopped unexpectedly")
        finally:
            work.close()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agy", required=True, type=Path, help="Absolute path to the Antigravity CLI")
    parser.add_argument("--workspace", required=True, type=Path, help="Dedicated Antigravity working directory")
    parser.add_argument("--state", required=True, type=Path, help="SQLite state file for this bot")
    parser.add_argument("--user-id", required=True, action="append", type=int, help="Allowed Telegram user ID")
    parser.add_argument("--timeout", default=180, type=int, help="Agent deadline in seconds")
    parser.add_argument("--model", help="Optional Antigravity model identifier")
    parser.add_argument("--pairing-origin", help="Shared HTTPS gateway that handles device approval")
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
        pairing = PairingGateway(args.pairing_origin, token) if args.pairing_origin else None
        listen(Telegram(token), set(args.user_id), Cursor(args.state), agent, pairing)
    except KeyboardInterrupt:
        return 0
    except TelegramError as error:
        print(f"Telegram rejected the polling connection (HTTP {error.code}).", file=sys.stderr)
        return 1
    except InboxInUse as error:
        print(error, file=sys.stderr)
        return 1
    except ValueError:
        print("Invalid bridge configuration.", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
