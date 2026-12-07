import json
import os
from contextlib import closing
from email.message import Message
from io import BytesIO
from pathlib import Path
import sys
import tempfile
from threading import Event
import time
import unittest
from unittest.mock import Mock, patch
from urllib.error import HTTPError
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "skills/torrentx"))
from telegram_agent import AgentError, Antigravity, CliHarness, TOKEN_ENV
from telegram_bridge import AgentWorker, Cursor, ReplyWorker, Telegram, TelegramError, handle, listen
from telegram_inbox import Inbox, InboxInUse, PER_ACCOUNT_LIMIT, QUEUE_TTL


def update(update_id=41, sender=9, chat_type="private", text="حمّل الفيلم على البي سي"):
    return {"update_id": update_id, "message": {
        "from": {"id": sender}, "chat": {"id": sender, "type": chat_type},
        "message_id": 2, "text": text,
    }}


class BridgeTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.database = Path(temporary.name) / "state.sqlite"
        self.cursor = Cursor(self.database)
        self.out = Mock()
        self.agent = Mock()
        self.agent.ask.return_value = "أُرسل الطلب إلى المحمّل"

    def test_preserves_user_text_and_deduplicates_after_restart(self):
        message = update()
        self.assertTrue(handle(message, {9}, self.cursor, self.agent, self.out))
        self.assertFalse(handle(message, {9}, Cursor(self.database), self.agent, self.out))
        self.agent.ask.assert_called_once_with(9, message["message"]["text"], self.cursor)
        self.out.send.assert_called_once_with(9, 2, "أُرسل الطلب إلى المحمّل")
        self.assertEqual(self.cursor.offset(), 42)

    def test_headless_harness_round_trip_records_and_resumes_each_session(self):
        samples = {
            "codex": [{"type":"thread.started","thread_id":"codex-session"},
                      {"type":"item.completed","item":{"type":"agent_message","text":"نعم"}},
                      {"type":"turn.completed"}],
            "claude": [{"type":"result","subtype":"success","session_id":"claude-session","result":"نعم"}],
            "opencode": [{"type":"text","sessionID":"opencode-session","part":{"text":"نعم"}}],
            "deepseek": [{"type":"session","sessionId":"deepseek-session"},
                         {"type":"final","sessionId":"deepseek-session","reason":{"kind":"completed"},"text":"نعم"}],
            "runner": [{"version":1,"status":"completed","session_id":"runner-session","reply":"نعم"}],
        }
        for kind, events in samples.items():
            with self.subTest(kind=kind):
                model = None if kind == "deepseek" else "sample-model"
                harness = CliHarness(kind, Path("agent.exe"), self.database.parent, 30, model)

                def run(command, *, input, stdout, env, **kwargs):
                    self.assertNotIn(TOKEN_ENV, env)
                    self.assertNotIn("TORRENTX_TMDB_TOKEN", env)
                    stdout.write(b"\n".join(json.dumps(event, ensure_ascii=False).encode() for event in events))
                    return Mock(returncode=0)

                with patch.dict(os.environ, {TOKEN_ENV:"fixture", "TORRENTX_TMDB_TOKEN":"fixture"}):
                    with patch("telegram_agent.subprocess.run", side_effect=run) as process:
                        prompt = "--model ; نص المستخدم"
                        self.assertEqual(harness.ask(9, prompt, self.cursor), "نعم")
                        self.assertEqual(harness.ask(9, prompt, Cursor(self.database)), "نعم")
                        call = process.call_args
                        if kind == "runner":
                            request = json.loads(call.kwargs["input"])
                            self.assertEqual(request["session_id"], "runner-session")
                            self.assertEqual(request["prompt"], prompt)
                        else:
                            self.assertIn(kind + "-session", call.args[0])
                            if kind == "opencode":
                                self.assertEqual(call.args[0][-2:], ["--", prompt])
                            else:
                                self.assertEqual(call.kwargs["input"], prompt.encode())
                self.assertIsNone(self.cursor.session(10, harness.scope))
                self.assertIsNone(self.cursor.session(9))
                self.assertEqual(self.cursor.session(9, harness.scope), kind + "-session")
        self.assertTrue(handle(update(text="/new"), {9}, self.cursor, self.agent, self.out))
        self.assertIsNone(self.cursor.session(9, harness.scope))

    def test_deepseek_rejects_incomplete_turn(self):
        harness = CliHarness("deepseek", Path("agent.exe"), self.database.parent, 30)
        with self.assertRaises(AgentError):
            harness.decode([
                b'{"type":"session","sessionId":"expected"}',
                b'{"type":"final","sessionId":"expected","reason":{"kind":"aborted"},"text":"partial"}',
            ])

    def test_attachment_notice_does_not_open_file_or_run_agent(self):
        message = update()
        del message["message"]["text"]
        message["message"]["document"] = {"file_id": "fixture"}
        self.assertTrue(handle(message, {9}, self.cursor, self.agent, self.out))
        self.assertFalse(handle(message, {9}, self.cursor, self.agent, self.out))
        self.assertIn("المرفقات", self.out.send.call_args.args[2])
        self.agent.ask.assert_not_called()

    def test_rejects_unknown_sender_and_group_even_for_owner(self):
        self.assertFalse(handle(update(sender=7), {9}, self.cursor, self.agent, self.out))
        self.assertFalse(handle(update(42, chat_type="supergroup"), {9}, self.cursor, self.agent, self.out))
        self.agent.ask.assert_not_called()
        self.out.send.assert_not_called()

    def test_device_approval_in_private_chat_is_separate_from_agent_access(self):
        ticket = "a" * 32
        pairing = Mock()
        pairing.link.side_effect = [(200, {"name":"PC"}), (200, {"approved":True})]
        message = update(sender=7, text=f"/start link_{ticket}")
        self.assertTrue(handle(message, {9}, self.cursor, self.agent, self.out, pairing))
        pairing.link.assert_called_once_with("preview", ticket, 7)
        self.assertEqual(self.out.send.call_args.kwargs, {"approve":ticket})

        callback = {"update_id":42, "callback_query":{
            "id":"tap", "data":f"link_{ticket}", "from":{"id":7},
            "message":{"chat":{"type":"private", "id":8}},
        }}
        self.assertFalse(handle(callback, {9}, self.cursor, self.agent, self.out, pairing))
        callback["update_id"] = 43
        callback["callback_query"]["message"]["chat"]["id"] = 7
        self.assertTrue(handle(callback, {9}, self.cursor, self.agent, self.out, pairing))
        pairing.link.assert_called_with("approve", ticket, 7)
        self.assertIn("تمت الموافقة", self.out.acknowledge_link.call_args.args[1])
        self.assertFalse(handle(update(44, sender=7), {9}, self.cursor, self.agent, self.out, pairing))
        self.agent.ask.assert_not_called()

    def test_downloads_opens_history_without_access_to_agent(self):
        pairing = Mock(origin="https://torrentx.example.com")
        self.assertTrue(handle(update(sender=7, text="/downloads"), {9}, self.cursor,
                               self.agent, self.out, pairing))
        self.assertEqual(self.out.send.call_args.kwargs,
                         {"downloads_url":"https://torrentx.example.com/?view=downloads"})
        self.assertFalse(handle(update(42, sender=7, chat_type="supergroup", text="/downloads"),
                                {9}, self.cursor, self.agent, self.out, pairing))
        self.agent.ask.assert_not_called()

    def test_running_agent_does_not_block_another_telegram_poll_or_control_commands(self):
        started, release, answered = Event(), Event(), Event()
        pairing = Mock(origin="https://torrentx.example.com")
        received = []
        def ask(*_):
            started.set()
            self.assertTrue(release.wait(4))
            return "انتهى طلب الإيجنت"

        self.agent.ask.side_effect = ask
        def send(_chat, message_id, text, **_options):
            if message_id == 2:
                received.append(text)
                answered.set()
            if message_id == 4:
                received.append(text)
                release.set()

        self.out.send.side_effect = send
        status = update(42, text="/status")
        status["message"]["message_id"] = 3
        downloads = update(43, text="/downloads")
        downloads["message"]["message_id"] = 4
        def poll(offset):
            if offset <= 41:
                return [update()]
            if offset == 42:
                self.assertTrue(started.wait(2))
                return [status, downloads]
            self.assertTrue(answered.wait(3))
            raise KeyboardInterrupt
        self.out.updates.side_effect = poll
        try:
            with self.assertRaises(KeyboardInterrupt):
                listen(self.out, {9}, self.cursor, self.agent, pairing)
        finally:
            release.set()
        self.assertEqual(self.out.send.call_args_list[0].args, (9, 3, "قيد التنفيذ: 1 · في الانتظار: 0"))
        self.assertIn("افتح سجل التنزيلات", received[0])
        self.assertEqual(received[1], "انتهى طلب الإيجنت")
        self.agent.ask.assert_called_once()

    def test_restart_keeps_queued_requests_and_never_replays_a_running_one(self):
        inbox = Inbox(self.cursor)
        self.assertEqual(inbox.enqueue(41, 9, 21, "طلب قد يكون بدأ"), "queued")
        self.assertEqual(inbox.enqueue(42, 9, 22, "طلب في الانتظار"), "queued")
        first, _, _, _ = inbox.take({9})
        self.assertEqual(inbox.status(9), (1, 1, None, 0))
        restarted = Inbox(Cursor(self.database))
        restarted.recover()
        self.assertEqual(restarted.status(9), (1, 0, "uncertain", 0))
        self.assertEqual(restarted.enqueue(41, 9, 21, "replay"), "duplicate")
        next_request, _, _, text = restarted.take({9})
        self.assertNotEqual(first, next_request)
        self.assertEqual(text, "طلب في الانتظار")
        with closing(self.cursor.open()) as db:
            self.assertIsNone(db.execute("SELECT text FROM agent_inbox WHERE id=?", (first,)).fetchone()[0])

    def test_queue_limits_expiration_and_cancel_scope(self):
        inbox = Inbox(self.cursor)
        for n in range(PER_ACCOUNT_LIMIT):
            self.assertEqual(inbox.enqueue(41+n, 9, 21+n, "first user"), "queued")
        self.assertEqual(inbox.enqueue(50, 9, 99, "over quota"), "full")
        self.assertEqual(inbox.enqueue(51, 8, 42, "other user"), "queued")
        self.assertFalse(inbox.cancel_latest(123))
        self.assertTrue(inbox.cancel_latest(9))
        self.assertEqual(inbox.status(9), (PER_ACCOUNT_LIMIT-1, 0, "cancelled", 0))
        self.assertEqual(inbox.status(8), (1, 0, None, 0))
        with closing(self.cursor.open()) as db, db:
            db.execute("UPDATE agent_inbox SET received=? WHERE user=9 AND state='queued'",
                       (int(time.time()) - QUEUE_TTL,))
        inbox.recover()
        self.assertEqual(inbox.status(9)[0], 0)
        self.assertEqual(inbox.take({9}), ())
        self.assertEqual(inbox.status(8), (0, 0, "cancelled", 0))

    def test_queued_new_is_applied_in_order_to_the_saved_conversation(self):
        inbox = Inbox(self.cursor)
        self.cursor.save_session(9, str(uuid4()))
        self.assertEqual(inbox.enqueue(41, 9, 21, "قبل"), "queued")
        self.assertEqual(inbox.enqueue(42, 9, 22, "/new"), "queued")
        self.assertEqual(inbox.enqueue(43, 9, 23, "بعد"), "queued")
        done = Event()
        observed = []
        def ask(user, text, cursor):
            observed.append((text, cursor.session(user)))
            return "رد"
        self.agent.ask.side_effect = ask
        self.out.send.side_effect = lambda _chat, message, _text: done.set() if message == 23 else None
        replies = ReplyWorker(inbox, {9}, self.out)
        work = AgentWorker(inbox, {9}, self.cursor, self.agent, replies.wake)
        replies.thread.start()
        work.thread.start()
        try:
            self.assertTrue(done.wait(3))
        finally:
            work.close()
            replies.close()
        self.assertEqual([x[0] for x in observed], ["قبل", "بعد"])
        self.assertIsNotNone(observed[0][1])
        self.assertIsNone(observed[1][1])

    def test_listener_lock_prevents_two_workers_recovering_the_same_queue(self):
        inbox = Inbox(self.cursor)
        with inbox.listen_lock():
            with self.assertRaises(InboxInUse):
                with Inbox(Cursor(self.database)).listen_lock():
                    pass
        with inbox.listen_lock():
            pass

    def test_cursor_accepts_a_lower_telegram_offset_after_a_long_idle_period(self):
        self.assertTrue(self.cursor.claim(900))
        with closing(self.cursor.open()) as db, db:
            db.execute("UPDATE cursor SET updated_at=?", (int(time.time()) - 7*86400,))
        self.assertEqual(self.cursor.offset(), 0)
        inbox = Inbox(self.cursor)
        self.assertEqual(inbox.enqueue(4, 9, 20, "بعد غياب"), "queued")
        self.assertEqual(self.cursor.offset(), 5)
        self.assertEqual(inbox.enqueue(4, 9, 20, "تكرار"), "duplicate")

    def test_unexpected_agent_error_reports_uncertainty_and_does_not_retry(self):
        inbox = Inbox(self.cursor)
        self.assertEqual(inbox.enqueue(41, 9, 21, "طلب"), "queued")
        notified = Event()
        self.agent.ask.side_effect = RuntimeError("private details")
        self.out.send.side_effect = lambda *_: notified.set()
        replies = ReplyWorker(inbox, {9}, self.out)
        work = AgentWorker(inbox, {9}, self.cursor, self.agent, replies.wake)
        replies.thread.start()
        work.thread.start()
        try:
            self.assertTrue(notified.wait(3))
        finally:
            work.close()
            replies.close()
        self.assertEqual(inbox.status(9), (0, 0, "uncertain", 0))
        self.assertIn("/status", self.out.send.call_args.args[2])
        self.assertNotIn("private details", self.out.send.call_args.args[2])
        self.agent.ask.assert_called_once()

    def test_flood_wait_preserves_the_unsent_parts_and_other_accounts_keep_receiving(self):
        inbox = Inbox(self.cursor)
        for update_id, user, message, parts in (
            (41, 9, 21, ["first", "second"]),
            (42, 9, 22, ["later"]),
            (43, 8, 23, ["other"]),
        ):
            self.assertEqual(inbox.enqueue(update_id, user, message, "request"), "queued")
            request, *_ = inbox.take({8, 9})
            inbox.queue_reply(request, parts, "done")

        clock = time.time()
        with patch("telegram_inbox.time.time", return_value=clock) as now:
            sender = ReplyWorker(inbox, {8, 9}, self.out)
            first, _ = inbox.take_reply({8, 9})
            sender.send(first)
            self.out.send.side_effect = TelegramError(429, 12)
            second, _ = inbox.take_reply({8, 9})
            sender.send(second)
            self.out.send.side_effect = None

            restarted = Inbox(Cursor(self.database))
            restarted.recover()
            sender = ReplyWorker(restarted, {8, 9}, self.out)
            other, _ = restarted.take_reply({8, 9})
            self.assertEqual(other.message, 23)
            sender.send(other)
            self.assertEqual(restarted.take_reply({8, 9}), (None, 12))
            self.assertEqual(restarted.status(9), (0, 0, None, 2))
            now.return_value = clock + 12
            remaining, _ = restarted.take_reply({8, 9})
            self.assertEqual(remaining.parts, ["second"])
            sender.send(remaining)
            later, _ = restarted.take_reply({8, 9})
            sender.send(later)
            self.assertEqual(restarted.status(9), (0, 0, "done", 0))
        self.assertEqual([call.args[2] for call in self.out.send.call_args_list],
                         ["first", "second", "other", "second", "later"])

    def test_pending_reply_survives_restart_but_ambiguous_send_is_not_repeated(self):
        inbox = Inbox(self.cursor)
        inbox.enqueue(41, 9, 21, "request")
        identifier, *_ = inbox.take({9})
        inbox.queue_reply(identifier, ["answer"], "done")

        restarted = Inbox(Cursor(self.database))
        restarted.recover()
        reply, _ = restarted.take_reply({9})
        self.assertEqual(reply.parts, ["answer"])
        restarted.recover()
        self.assertEqual(restarted.take_reply({9}), (None, None))
        self.assertEqual(restarted.status(9), (0, 0, "reply_unconfirmed", 0))
        self.assertEqual(restarted.enqueue(41, 9, 21, "request"), "duplicate")
        self.agent.ask.assert_not_called()

    def test_transport_timeout_does_not_repeat_send_and_definitive_error_is_reported(self):
        inbox = Inbox(self.cursor)
        sender = ReplyWorker(inbox, {9}, self.out)
        for number, (error, state) in enumerate((
            (TelegramError(), "reply_unconfirmed"),
            (TelegramError(403), "reply_failed"),
        ), start=41):
            inbox.enqueue(number, 9, number, "request")
            identifier, *_ = inbox.take({9})
            inbox.queue_reply(identifier, ["answer"], "done")
            reply, _ = inbox.take_reply({9})
            self.out.send.side_effect = error
            sender.send(reply)
            self.assertEqual(inbox.status(9), (0, 0, state, 0))
            self.assertEqual(inbox.take_reply({9}), (None, None))
        self.assertEqual(self.out.send.call_count, 2)

    def test_retry_after_is_read_from_the_telegram_response_body(self):
        telegram = Telegram("1234:test")
        payload = b'{"ok":false,"error_code":429,"parameters":{"retry_after":17}}'
        headers = Message()
        headers["Retry-After"] = "3"
        error = HTTPError("https://api.telegram.org", 429, "rate", headers, BytesIO(payload))
        telegram.openers.opener = Mock()
        telegram.openers.opener.open.side_effect = error
        with self.assertRaises(TelegramError) as raised:
            telegram.send(9, 21, "reply")
        self.assertEqual((raised.exception.code, raised.exception.retry_after), (429, 17))

    def test_new_resets_only_the_senders_session_and_ignores_replays(self):
        self.cursor.save_session(9, str(uuid4()))
        other_session = str(uuid4())
        self.cursor.save_session(8, other_session)
        message = update(text="/new")
        self.assertTrue(handle(message, {9, 8}, self.cursor, self.agent, self.out))
        self.assertIsNone(Cursor(self.database).session(9))
        self.assertEqual(self.cursor.session(8), other_session)
        self.agent.ask.assert_not_called()
        self.out.send.assert_called_once()
        self.assertIn("محادثة جديدة", self.out.send.call_args.args[2])
        next_session = str(uuid4())
        self.cursor.save_session(9, next_session)
        self.assertFalse(handle(message, {9, 8}, Cursor(self.database), self.agent, self.out))
        self.assertEqual(self.cursor.session(9), next_session)

    def test_new_from_group_or_unapproved_sender_does_not_reset_history(self):
        original = str(uuid4())
        self.cursor.save_session(9, original)
        self.assertFalse(handle(update(sender=8, text="/new"), {9}, self.cursor, self.agent, self.out))
        self.assertFalse(handle(update(42, chat_type="supergroup", text="/new"),
                                {9}, self.cursor, self.agent, self.out))
        self.assertEqual(self.cursor.session(9), original)
        self.agent.ask.assert_not_called()
        self.out.send.assert_not_called()

    def test_uncertain_reply_does_not_repeat_an_agent_action(self):
        self.out.send.side_effect = TelegramError()
        with self.assertRaises(TelegramError):
            handle(update(), {9}, self.cursor, self.agent, self.out)
        self.assertFalse(handle(update(), {9}, Cursor(self.database), self.agent, self.out))
        self.agent.ask.assert_called_once()

    def test_timeout_reply_tells_owner_to_check_before_retry(self):
        self.agent.ask.side_effect = AgentError("test timeout")
        self.assertTrue(handle(update(), {9}, self.cursor, self.agent, self.out))
        self.assertIn("قبل إعادة الطلب", self.out.send.call_args.args[2])

    def test_filtered_answer_does_not_forward_private_urls(self):
        self.agent.ask.return_value = "النتيجة https://example.test/video?secret=1 و " + "a" * 40
        handle(update(), {9}, self.cursor, self.agent, self.out)
        self.assertEqual(self.out.send.call_args.args[2], "النتيجة [رابط محجوب] و [بصمة محجوبة]")

    def test_long_reply_reaches_telegram_in_order_with_sensitive_links_filtered(self):
        self.agent.ask.return_value = "أ" * 1799 + "\n" + "ب" * 1799 + "\nhttps://example.test/private\nالنهاية"
        handle(update(), {9}, self.cursor, self.agent, self.out)
        parts = [args.args[2] for args in self.out.send.call_args_list]
        self.assertEqual(len(parts), 3)
        self.assertTrue(all(len(part) <= 1800 for part in parts))
        self.assertEqual(parts[-1], "[رابط محجوب]\nالنهاية")
        self.assertTrue(parts[0].startswith("أ") and parts[1].startswith("ب"))
        self.agent.ask.assert_called_once()

    def test_agent_preserves_user_messages_and_resumes_their_existing_session(self):
        call = Antigravity(Path("agy.exe"), self.database.parent, 15, "test-model")
        sessions = {}
        sent = []

        def complete(command, **options):
            self.assertNotIn(TOKEN_ENV, options["env"])
            self.assertNotIn("--mode", command)
            settings = json.loads(command[command.index("--settings") + 1])
            self.assertEqual(settings, {"permissions":{"allow":["mcp(trx/*)"]}})
            request = json.loads(options["input"])
            user_id = int(options["cwd"].name)
            existing = command[command.index("--conversation") + 1] if "--conversation" in command else None
            self.assertEqual(existing, sessions.get(user_id))
            if not existing:
                sessions[user_id] = str(uuid4())
            text = request["message"]["content"]
            sent.append(text)
            result = {"status":"SUCCESS","conversation_id":sessions[user_id],"response":text}
            options["stdout"].write(json.dumps({"event":"result","result":result}).encode() + b"\n")
            return Mock(returncode=0)

        with patch.dict(os.environ, {TOKEN_ENV:"private"}), patch(
            "telegram_agent.subprocess.run", side_effect=complete
        ):
            self.assertEqual(call.ask(9, "ابحث", self.cursor), "ابحث")
            self.assertEqual(call.ask(8, "طلب آخر", self.cursor), "طلب آخر")
            self.assertEqual(call.ask(9, "الخيار الثاني", Cursor(self.database)), "الخيار الثاني")
        self.assertNotEqual(self.cursor.session(9), self.cursor.session(8))
        self.assertEqual(sent, ["ابحث", "طلب آخر", "الخيار الثاني"])

    def test_agent_does_not_replay_an_empty_final_reply(self):
        call = Antigravity(Path("agy.exe"), self.database.parent, 15)
        session = str(uuid4())

        def complete(_command, **options):
            result = {"status":"SUCCESS","conversation_id":session,"response":""}
            options["stdout"].write(json.dumps({"event":"result","result":result}).encode() + b"\n")
            return Mock(returncode=0)

        with patch("telegram_agent.subprocess.run", side_effect=complete) as runner:
            with self.assertRaises(AgentError):
                call.ask(9, "حمّل الفيلم", self.cursor)
            runner.assert_called_once()
        self.assertEqual(self.cursor.session(9), session)


if __name__ == "__main__":
    unittest.main()
