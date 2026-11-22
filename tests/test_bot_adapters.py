"""Optional bot callbacks execute JSON locally; no chat-platform connection."""
import asyncio
import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import types
import unittest
from unittest.mock import AsyncMock, Mock, patch

sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'skills/torrentx'))
import bot_configuration
from runtime_config import write_json


class BotFiles(unittest.TestCase):
    def setUp(self):
        tmp=tempfile.TemporaryDirectory();self.addCleanup(tmp.cleanup);self.root=Path(tmp.name)
        environment=patch.dict(os.environ,TORRENTX_CONFIG_DIR=str(self.root/'profile'))
        environment.start();self.addCleanup(environment.stop)
        self.legacy=self.root/'legacy.json'


class ConfigurationTests(BotFiles):
    def test_read_only_legacy_fallback_and_independent_section_updates(self):
        original={'telegram':{'token':'original-tg'},'discord':{'token':'original-dc'},'extra':'preserve'}
        self.legacy.write_text(json.dumps(original))
        telegram=bot_configuration.load(self.legacy);discord=bot_configuration.load(self.legacy)
        self.assertFalse((self.root/'profile').exists())
        telegram['telegram']['allowed_user_ids']=[1]
        discord['discord']['allowed_user_ids']=[2]
        bot_configuration.save_section('telegram',telegram['telegram'],self.legacy)
        bot_configuration.save_section('discord',discord['discord'],self.legacy)
        actual=bot_configuration.load(self.legacy)
        self.assertEqual(actual['telegram']['allowed_user_ids'],[1])
        self.assertEqual(actual['discord']['allowed_user_ids'],[2])
        self.assertEqual(actual['telegram']['token'],'original-tg')
        self.assertEqual(actual['extra'],'preserve')
        self.assertEqual(json.loads(self.legacy.read_text()),original)

    def test_malformed_config_does_not_reset_owner_or_create_files(self):
        self.legacy.write_text('{bad json')
        with self.assertRaises(ValueError):bot_configuration.load(self.legacy)
        self.assertFalse((self.root/'profile').exists())

    def test_chunks_preserve_all_unicode_within_utf16_limits(self):
        text='a'*2000+'\U0001f600'*3000+'\u0628\u200f'*1500
        chunks=bot_configuration.message_chunks(text)
        self.assertEqual(''.join(chunks),text)
        self.assertTrue(all(len(chunk.encode('utf-16-le'))//2<=3900 for chunk in chunks))
        self.assertEqual(bot_configuration.message_chunks(''),[])


@unittest.skipUnless(importlib.util.find_spec('requests'), 'Optional requests dependency')
class TelegramTests(BotFiles):
    def test_large_replies_are_plain_text_complete_and_bounded(self):
        import telegram_bot
        bot=telegram_bot.TelegramBot('fake-not-real')
        bot.send_request=Mock(return_value={'ok':True})
        text='\U0001f600'*5000
        bot.send_message(1,text)
        payloads=[call.args[1] for call in bot.send_request.call_args_list]
        self.assertEqual(''.join(payload['text'] for payload in payloads),text)
        self.assertTrue(all('parse_mode' not in payload for payload in payloads))

    def test_transport_errors_do_not_log_bot_tokens(self):
        import telegram_bot
        with patch.object(telegram_bot.requests,'post',side_effect=ConnectionError('https://api.telegram.org/botSECRET')):
            with self.assertLogs(telegram_bot.logger,level='ERROR') as records:
                self.assertIsNone(telegram_bot.TelegramBot('SECRET').send_request('getUpdates'))
        self.assertNotIn('SECRET',''.join(records.output))

    def test_real_callback_executes_only_explicit_json_shift(self):
        import telegram_bot
        write_json(self.root/'profile/bot_config.json',{'telegram':{'allowed_user_ids':[1]}})
        source=self.root/'ar.srt';source.write_text('1\n00:00:10,000 --> 00:00:12,000\ntext\n')
        output=self.root/'new.srt'
        request={'schema_version':1,'operation':'subtitle_shift','subtitle_path':str(source),'offset_seconds':1,'output_path':str(output)}
        done=threading.Event();results=[]
        def send(chat,text,*args,**kwargs):
            try:value=json.loads(text)
            except ValueError:return
            results.append(value);done.set()
        bot=telegram_bot.TelegramBot('fake-not-real');bot.send_message=send;bot.send_chat_action=Mock()
        with patch.object(telegram_bot.requests,'post',side_effect=AssertionError('No external bot messages')):
            bot.handle_message({'chat':{'id':1,'type':'private'},'from':{'id':1},'message_id':1,'text':json.dumps(request)})
            self.assertTrue(done.wait(5))
        self.assertEqual(results[0]['state'],'completed')
        self.assertIn('00:00:11,000',output.read_text())
        self.assertIn('00:00:10,000',source.read_text())


@unittest.skipUnless(importlib.util.find_spec('discord'), 'Optional discord.py dependency')
class DiscordTests(unittest.IsolatedAsyncioTestCase):
    async def test_real_discord_callback_preserves_agent_decision_boundary(self):
        import discord_bot
        with tempfile.TemporaryDirectory() as folder, patch.dict(os.environ,TORRENTX_CONFIG_DIR=folder):
            write_json(Path(folder)/'bot_config.json',{'discord':{'allowed_user_ids':[1]}})
            reply=types.SimpleNamespace(edit=AsyncMock())
            class Typing:
                async def __aenter__(self):pass
                async def __aexit__(self,*args):pass
            message=types.SimpleNamespace(author=types.SimpleNamespace(id=1,bot=False,name='fixture'),
                content='ordinary film recommendation question',reply=AsyncMock(return_value=reply),
                channel=types.SimpleNamespace(typing=Typing))
            await discord_bot.on_message(message)
            result=json.loads(reply.edit.call_args.kwargs['content'])
            self.assertEqual(result['state'],'needs_agent_decision')
            self.assertIsNone(result['operation'])


if __name__=='__main__':unittest.main()
