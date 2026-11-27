import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "skills/torrentx"))
from telegram_acp import AgentError, Antigravity, permission_outcome
from telegram_bridge import Cursor, TelegramError, handle
from telegram_mcp import allowed, filter_tools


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

    def test_acp_approval_is_exact_and_limited_to_the_current_session(self):
        request = {"sessionId":"current", "toolCall":{
            "toolCallId":"tool-1", "kind":"other", "status":"pending", "name":"mcp_trx_telegram_download",
        }, "options":[{"kind":"allow_always","optionId":"always"},{"kind":"allow_once","optionId":"once"}]}
        self.assertEqual(permission_outcome(request, "current"), {"outcome":"selected","optionId":"once"})
        self.assertEqual(permission_outcome(request, "other"), {"outcome":"cancelled"})
        self.assertEqual(permission_outcome(request, None), {"outcome":"cancelled"})
        for name in ("shell", "mcp_other_download", "mcp_trx_download", "mcp_trx_telegram_download_extra"):
            request["toolCall"]["name"] = name
            self.assertEqual(permission_outcome(request, "current"), {"outcome":"cancelled"})

    def test_session_mcp_exposes_and_forwards_only_the_scoped_tools(self):
        core = {"name":"download","inputSchema":{"type":"object","required":["reference"]}}
        reply = {"result":{"tools":[core,{"name":"play"},{"name":"storage"}]}}
        self.assertEqual(filter_tools(reply)["result"]["tools"], [core])
        self.assertTrue(allowed({"method":"tools/call","params":{"name":"download"}}))
        self.assertFalse(allowed({"method":"tools/call","params":{"name":"play"}}))
        self.assertFalse(allowed({"method":"tools/call","params":{"name":["download"]}}))

    def test_acp_reuses_users_session_and_resumes_it_after_restart(self):
        clients = [Mock(), Mock()]
        with patch("telegram_acp.AcpClient", side_effect=clients) as factory:
            call = Antigravity(Path("agy.exe"), Path("torrentx.exe"), self.database.parent, 15)
            methods = []

            def respond(method, params, _deadline, chunks=None):
                methods.append((method, params))
                if method == "initialize":
                    return {"protocolVersion": 1}
                if method == "session/new":
                    return {"sessionId": str(uuid4())}
                if method == "session/prompt":
                    current = json.loads(params["prompt"][0]["text"].splitlines()[-1])
                    chunks.append(json.dumps({"request_id":current["request_id"],"reply":current["text"]}))
                    return {"stopReason":"end_turn"}
                return {}

            for child in clients:
                child.rpc.side_effect = respond
            self.assertEqual(call.ask(9, "ابحث", self.cursor), "ابحث")
            session = self.cursor.session(9)
            self.assertEqual(call.ask(9, "الخيار الثاني", self.cursor), "الخيار الثاني")
            self.assertEqual(call.ask(8, "طلب آخر", self.cursor), "طلب آخر")
            self.assertNotEqual(session, self.cursor.session(8))
            self.assertEqual(factory.call_count, 1)
            call.close()
            self.assertEqual(call.ask(9, "تحميل", Cursor(self.database)), "تحميل")
            self.assertEqual(factory.call_count, 2)
            self.assertEqual([p["sessionId"] for m,p in methods if m == "session/resume"], [session])
            sent = [p["sessionId"] for m,p in methods if m == "session/prompt"]
            self.assertEqual(sent, [session,session,self.cursor.session(8),session])
            configured = [p for m,p in methods if m == "session/new"]
            self.assertEqual(configured[0]["mcpServers"][0]["name"], "trx_telegram")
            self.assertNotEqual(configured[0]["cwd"], configured[1]["cwd"])

    def test_acp_never_replays_when_answer_is_stale(self):
        with patch("telegram_acp.AcpClient") as factory:
            child = factory.return_value
            methods = []
            def respond(method, params, _deadline, chunks=None):
                methods.append(method)
                if method == "initialize":
                    return {"protocolVersion":1}
                if method == "session/new":
                    return {"sessionId":str(uuid4())}
                if method == "session/prompt":
                    chunks.append('{"request_id":"stale","reply":"downloaded"}')
                    return {"stopReason":"end_turn"}
                return {}
            child.rpc.side_effect = respond
            client = Antigravity(Path("agy.exe"), Path("torrentx.exe"), self.database.parent, 15)
            with self.assertRaises(AgentError):
                client.ask(9, "حمّل الفيلم", self.cursor)
            self.assertEqual(methods.count("session/prompt"), 1)
            child.close.assert_called_once()


if __name__ == "__main__":
    unittest.main()
