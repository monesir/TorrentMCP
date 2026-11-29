import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "skills/torrentx"))
from telegram_agent import AgentError, Antigravity, TOKEN_ENV
from telegram_bridge import Cursor, TelegramError, handle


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
