# -*- coding: utf-8 -*-
"""
Telegram Bot for TorrentX & AI Assistant
Allows remote control of downloads, playback, and subtitle sync from Telegram.
"""

import os
import sys
import time
import json
import logging
import threading
import requests

if sys.stdout is None:
    sys.stdout = open(os.devnull, "w", encoding="utf-8")
if sys.stderr is None:
    sys.stderr = open(os.devnull, "w", encoding="utf-8")

CURRENT_DIR = os.path.dirname(os.path.abspath(__file__))
if CURRENT_DIR not in sys.path:
    sys.path.insert(0, CURRENT_DIR)

from ai_assistant import execute_user_action
from bot_configuration import load as load_bot_config, save_section, message_chunks
from runtime_config import config_dir

logging.basicConfig(level=logging.INFO, format="%(asctime)s [%(levelname)s] %(message)s")
logger = logging.getLogger("TorrentX-Telegram")

CONFIG_PATH = str(config_dir() / "bot_config.json")
LEGACY_CONFIG_PATH = os.path.join(CURRENT_DIR, "bot_config.json")


def load_config():
    return load_bot_config(LEGACY_CONFIG_PATH)


def save_config(cfg):
    save_section("telegram", cfg["telegram"], LEGACY_CONFIG_PATH)


class TelegramBot:
    def __init__(self, token):
        self.token = token
        self.base_url = f"https://api.telegram.org/bot{self.token}"
        self.offset = 0
        self.running = True

    def send_request(self, method, payload=None, timeout=35):
        url = f"{self.base_url}/{method}"
        try:
            r = requests.post(url, json=payload, timeout=timeout)
            return r.json()
        except requests.exceptions.Timeout:
            return None
        except Exception as e:
            logger.error("Telegram API error (%s): %s", method, type(e).__name__)
            return None

    def send_message(self, chat_id, text, reply_to_message_id=None):
        result = None
        for chunk in message_chunks(text):
            payload = {"chat_id": chat_id, "text": chunk, "disable_web_page_preview": True}
            if reply_to_message_id:
                payload["reply_to_message_id"] = reply_to_message_id
            result = self.send_request("sendMessage", payload, timeout=15)
            if not result or not result.get("ok"):
                break
        return result

    def send_chat_action(self, chat_id, action="typing"):
        payload = {"chat_id": chat_id, "action": action}
        self.send_request("sendChatAction", payload, timeout=10)

    def handle_message(self, msg):
        chat = msg.get("chat", {})
        chat_id = chat.get("id")
        user = msg.get("from", {})
        user_name = user.get("first_name", "صديقي")
        text = (msg.get("text") or "").strip()
        msg_id = msg.get("message_id")

        if not text or not chat_id:
            return

        cfg = load_config()
        allowed = cfg["telegram"].get("allowed_user_ids", cfg["telegram"].get("allowed_chat_ids", []))
        sender_id = user.get("id") or chat_id

        # Auto-claim: if list is empty, claim first direct user (not group) as authorized owner
        if not allowed and chat.get("type") == "private":
            allowed.append(sender_id)
            cfg["telegram"]["allowed_user_ids"] = allowed
            save_config(cfg)
            welcome_owner = (
                f"🎉 أهلاً بك يا {user_name}!\n\n"
                f"تم اعتماد حسابك كمالك ومتحكم رئيسي بالبوت بنجاح.\n"
                f"معرّفك (ID): `{sender_id}`\n\n"
                "أرسل طلب JSON جهزه الإيجنت لتنفيذ العملية المحددة."
            )
            self.send_message(chat_id, welcome_owner, reply_to_message_id=msg_id)

        # Check authorization by personal user ID
        if sender_id not in allowed:
            self.send_message(
                chat_id,
                "⛔ عذراً، هذا البوت شخصي ومخصص للتحكم بجهاز الكمبيوتر الخاص بمالكه فقط.",
                reply_to_message_id=msg_id
            )
            return

        # Commands
        if text.startswith(("/start", "/help")):
            self.send_message(chat_id,
                "أرسل طلب تنفيذ JSON جهزه الإيجنت بعد البحث والاختيار. كل طلب ينفذ عملية مستقلة: "
                "download أو play أو subtitle_sync أو status.\n"
                "الأوامر النصية تعيد needs_agent_decision ولا تبدأ بحثًا أو تنزيلًا.\n"
                'مثال: {"schema_version":1,"operation":"status","job_id":"معرّف العملية"}\n'
                "/status يعرض حالة البوت والملفات المحلية فقط.", reply_to_message_id=msg_id)
            return

        if text.startswith("/status"):
            d_dir = os.path.expanduser(r"~\Downloads")
            files_count = 0
            recent_file = "لا يوجد"
            if os.path.exists(d_dir):
                m_files = [f for f in os.listdir(d_dir) if f.lower().endswith((".mkv", ".mp4", ".avi"))]
                files_count = len(m_files)
                if m_files:
                    latest = max([os.path.join(d_dir, f) for f in m_files], key=os.path.getmtime)
                    recent_file = os.path.basename(latest)

            status_text = (
                "📊 **حالة الخادم وجهاز الكمبيوتر:**\n\n"
                f"• **النظام:** متصل ويعمل بنجاح ✅\n"
                f"• **مجلد Downloads:** به {files_count} ملفات فيديو\n"
                f"• **آخر ملف فيديو معدل:**\n`{recent_file}`\n\n"
                "جاهز لتلقي أوامرك!"
            )
            self.send_message(chat_id, status_text, reply_to_message_id=msg_id)
            return

        # Regular intent handling
        self.send_chat_action(chat_id, "typing")
        self.send_message(chat_id, "⏳ جاري التحقق من طلب JSON وتنفيذ العملية المحددة...", reply_to_message_id=msg_id)

        def process_request():
            try:
                _, result = execute_user_action(text)
                self.send_message(chat_id, result)
            except Exception as error:
                logger.error("JSON execution failed: %s", type(error).__name__)
                self.send_message(chat_id, "تعذر تنفيذ طلب JSON؛ راجع حالة العملية والإعدادات المحلية.")

        threading.Thread(target=process_request, daemon=True).start()

    def poll_updates(self):
        payload = {"offset": self.offset, "timeout": 25}
        res = self.send_request("getUpdates", payload, timeout=30)
        if not res or not res.get("ok"):
            return

        for update in res.get("result", []):
            self.offset = update["update_id"] + 1
            if "message" in update:
                self.handle_message(update["message"])

    def start(self):
        logger.info("🚀 Telegram Bot is running in polling mode...")
        print(f"🚀 Telegram Bot started! Waiting for messages...")
        while self.running:
            try:
                self.poll_updates()
            except Exception as e:
                logger.error(f"Polling loop exception: {e}")
                time.sleep(3)

def main():
    cfg = load_config()
    token = cfg.get("telegram", {}).get("token", "").strip()

    if not token or token == "YOUR_TELEGRAM_BOT_TOKEN_HERE":
        print("\n" + "="*60)
        print("🤖 [TorrentX Telegram Bot Setup]")
        print("="*60)
        print("لم يتم العثور على توكن البوت في bot_config.json.")
        print("للحصول على توكن مجاني وسريع:")
        print("1. افتح تطبيق تيليجرام وابحث عن @BotFather")
        print("2. أرسل الأمر /newbot واتبع التعليمات لاختيار اسم للبوت.")
        print("3. سيعطيك BotFather رمز التوكن (مثل: 7123456789:AAHq...)")
        print("="*60)
        token_input = input("أدخل توكن البوت هنا (أو اضغط Enter للإلغاء): ").strip()
        if token_input:
            cfg["telegram"]["token"] = token_input
            save_config(cfg)
            token = token_input
        else:
            print("❌ تم الإلغاء. يرجى وضع التوكن في bot_config.json ثم إعادة التشغيل.")
            return

    bot = TelegramBot(token)
    bot.start()

if __name__ == "__main__":
    main()
