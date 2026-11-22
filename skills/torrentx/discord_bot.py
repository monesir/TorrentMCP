# -*- coding: utf-8 -*-
"""
Discord Bot for TorrentX & AI Assistant
Allows remote control of downloads, playback, and subtitle sync from Discord.
"""

import os
import sys
import json
import logging
import asyncio

if sys.stdout is None:
    sys.stdout = open(os.devnull, "w", encoding="utf-8")
if sys.stderr is None:
    sys.stderr = open(os.devnull, "w", encoding="utf-8")
import discord
from discord.ext import commands

CURRENT_DIR = os.path.dirname(os.path.abspath(__file__))
if CURRENT_DIR not in sys.path:
    sys.path.insert(0, CURRENT_DIR)

from ai_assistant import execute_user_action
from bot_configuration import load as load_bot_config, save_section, message_chunks
from runtime_config import config_dir

logging.basicConfig(level=logging.INFO, format="%(asctime)s [%(levelname)s] %(message)s")
logger = logging.getLogger("TorrentX-Discord")

CONFIG_PATH = str(config_dir() / "bot_config.json")
LEGACY_CONFIG_PATH = os.path.join(CURRENT_DIR, "bot_config.json")


def load_config():
    return load_bot_config(LEGACY_CONFIG_PATH)


def save_config(cfg):
    save_section("discord", cfg["discord"], LEGACY_CONFIG_PATH)


intents = discord.Intents.default()
intents.message_content = True
bot = commands.Bot(command_prefix="!", intents=intents)

@bot.event
async def on_ready():
    logger.info(f"🚀 Discord Bot connected as {bot.user.name} (ID: {bot.user.id})")
    print(f"🚀 Discord Bot is active as {bot.user.name}!")

@bot.command(name="status")
async def cmd_status(ctx):
    cfg = load_config()
    allowed = cfg["discord"].get("allowed_user_ids", [])
    if allowed and ctx.author.id not in allowed:
        await ctx.reply("⛔ عذراً، هذا البوت خاص بمالك الجهاز فقط.")
        return

    d_dir = os.path.expanduser(r"~\Downloads")
    files_count = 0
    recent_file = "لا يوجد"
    if os.path.exists(d_dir):
        m_files = [f for f in os.listdir(d_dir) if f.lower().endswith((".mkv", ".mp4", ".avi"))]
        files_count = len(m_files)
        if m_files:
            latest = max([os.path.join(d_dir, f) for f in m_files], key=os.path.getmtime)
            recent_file = os.path.basename(latest)

    embed = discord.Embed(title="📊 حالة خادم TorrentX وجهاز الكمبيوتر", color=0x38bdf8)
    embed.add_field(name="حالة النظام", value="متصل ويعمل بكفاءة ✅", inline=False)
    embed.add_field(name="ملفات الفيديو في Downloads", value=f"{files_count} ملف", inline=True)
    embed.add_field(name="آخر ملف فيديو معدل", value=f"`{recent_file}`", inline=False)
    await ctx.reply(embed=embed)

@bot.command(name="help_cmd", aliases=["مساعدة", "تعليمات"])
async def cmd_help(ctx):
    embed = discord.Embed(title="📖 دليل استخدام بوت TorrentX", color=0x22c55e)
    embed.description = (
        "أرسل طلب JSON جهزه الإيجنت بعد البحث والاختيار. كل طلب ينفذ عملية واحدة.\n"
        "التنزيل download، التشغيل play، المزامنة subtitle_sync، وحالة العملية status.\n"
        "الأوامر النصية تعيد needs_agent_decision دون بحث أو تنزيل.\n"
        "!status يعرض حالة البوت والملفات المحلية فقط."
    )
    await ctx.reply(embed=embed)

@bot.event
async def on_message(message):
    # Ignore bot's own messages
    if message.author.bot:
        return

    # Handle prefixed commands first
    if message.content.startswith("!"):
        await bot.process_commands(message)
        return

    text = message.content.strip()
    if not text:
        return

    cfg = load_config()
    allowed = cfg["discord"].get("allowed_user_ids", [])

    # Auto-claim owner if allowed_user_ids is empty
    if not allowed:
        allowed.append(message.author.id)
        cfg["discord"]["allowed_user_ids"] = allowed
        save_config(cfg)
        welcome_owner = (
            f"🎉 أهلاً بك يا {message.author.name}!\n\n"
            f"تم تسجيل حسابك كمالك ومتحكم وحيد بالبوت بنجاح.\n"
            f"معرّفك (User ID): `{message.author.id}`\n"
            "أرسل طلب JSON جهزه الإيجنت لتنفيذ العملية المحددة."
        )
        await message.reply(welcome_owner)

    # Security check
    if message.author.id not in allowed:
        await message.reply("⛔ عذراً، هذا البوت شخصي ومخصص للتحكم بجهاز الكمبيوتر الخاص بمالكه فقط.")
        return

    # Processing indicator with immediate message
    wait_msg = await message.reply("⏳ جاري التحقق من طلب JSON وتنفيذ العملية المحددة...")
    async with message.channel.typing():
        try:
            _, result = await asyncio.to_thread(execute_user_action, text)
            chunks = message_chunks(result, 1900)
            if chunks:
                await wait_msg.edit(content=chunks[0])
                for chunk in chunks[1:]:
                    await message.reply(chunk)
        except Exception as error:
            logger.error("JSON execution failed: %s", type(error).__name__)
            await wait_msg.edit(content="تعذر تنفيذ طلب JSON؛ راجع حالة العملية والإعدادات المحلية.")


def main():
    cfg = load_config()
    token = cfg.get("discord", {}).get("token", "").strip()

    if not token or token == "YOUR_DISCORD_BOT_TOKEN_HERE":
        print("\n" + "="*60)
        print("🤖 [TorrentX Discord Bot Setup]")
        print("="*60)
        print("لم يتم العثور على توكن بوت الديسكورد في bot_config.json.")
        print("للحصول على توكن ديسكورد:")
        print("1. ادخل إلى: https://discord.com/developers/applications")
        print("2. أنشئ تطبيقا جديداً (New Application) ثم اذهب لتبويب Bot.")
        print("3. فعّل (Message Content Intent) وانسخ الـ Token.")
        print("="*60)
        token_input = input("أدخل توكن بوت ديسكورد هنا (أو اضغط Enter للإلغاء): ").strip()
        if token_input:
            cfg["discord"]["token"] = token_input
            save_config(cfg)
            token = token_input
        else:
            print("❌ تم الإلغاء. يرجى وضع التوكن في bot_config.json ثم إعادة التشغيل.")
            return

    bot.run(token)

if __name__ == "__main__":
    main()
