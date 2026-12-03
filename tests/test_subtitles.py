"""Subtitle identity, archive selection and timing contracts; no public media."""
import io
import json
import os
from pathlib import Path
import subprocess
import struct
import sys
import tempfile
import unittest
from unittest.mock import patch
import zipfile

sys.path.insert(0,str(Path(__file__).resolve().parents[1]/"skills"/"torrentx"))
import execution
import subtitle_files
import subtitle_manager
import subtitle_matching
import subtitle_timing
import subtitle_encoding

SRT="1\n00:00:10,000 --> 00:00:12,000\nترجمة تجريبية\n\n2\n00:10:00,000 --> 00:10:02,000\nالسطر الثاني\n"


class Response(io.BytesIO):
    pass


class MatchingTests(unittest.TestCase):
    def test_local_hash_uses_only_file_size_and_both_64k_ends(self):
        with tempfile.TemporaryDirectory() as folder:
            path=Path(folder)/"movie.mkv"
            path.write_bytes(struct.pack("<Q",3)*8192+b"ignored middle"+struct.pack("<Q",7)*8192)
            value=subtitle_matching.local_video_identity(path)
            expected=path.stat().st_size+8192*(3+7)
            self.assertEqual(value["opensubtitles_hash"],f"{expected:016x}")
            self.assertEqual(value["evidence_source"],"local_file")
            path.write_bytes(b"tiny")
            self.assertNotIn("opensubtitles_hash",subtitle_matching.local_video_identity(path))

    def test_source_claims_require_release_tokens_not_title_fragments_or_group_names(self):
        for name in ("Lost", "Paramount", "Remux", "FGT", "Lord of the Rings"):
            self.assertEqual(subtitle_matching.release_source_claim(name),"unknown")
        self.assertEqual(subtitle_matching.release_source_claim("Film.2160p.BluRay.REMUX"),"bluray")
        self.assertEqual(subtitle_matching.release_source_claim("Film.1080p.WEB-DL"),"web")

    def test_exact_episode_filename_size_and_hash_are_sent_but_not_called_confirmed(self):
        body={"subtitles":[{"id":"ar","lang":"ara","url":"https://example.invalid/ar.srt"},
                           {"id":"en","lang":"eng","url":"https://example.invalid/en.srt"}]}
        identity={"opensubtitles_hash":"0123456789abcdef","size_bytes":999,"filename":"Show.S01E02 & group.mkv","evidence_source":"local_file"}
        with patch.object(subtitle_matching,"urlopen",return_value=Response(json.dumps(body).encode())) as request:
            result=subtitle_matching.search_stremio("tt123","ar",1,2,identity)
        url=request.call_args.args[0].full_url
        self.assertIn("/series/tt123:1:2/videoHash=0123456789abcdef&videoSize=999&filename=Show.S01E02%20%26%20group.mkv.json",url)
        self.assertEqual(result["count"],1)
        self.assertEqual(result["subtitles"][0]["match_evidence"]["hash_match"],"unknown")
        self.assertEqual(result["subtitles"][0]["timing_status"],"unknown")

    def test_provider_hash_confirmation_and_non_arabic_language_are_preserved(self):
        body={"subtitles":[{"id":"ja","lang":"jpn","url":"https://example.invalid/ja.ass","moviehash_match":True}]}
        with patch.object(subtitle_matching,"urlopen",return_value=Response(json.dumps(body).encode())):
            result=subtitle_matching.search_stremio("tt123","ja",identity={"opensubtitles_hash":"0123456789abcdef"})
        self.assertEqual(result["subtitles"][0]["language"],"jpn")
        self.assertEqual(result["subtitles"][0]["match_evidence"]["hash_match"],"provider_reported")
        self.assertEqual(result["subtitles"][0]["timing_status"],"unknown")

    def test_wrong_identity_and_invalid_fields_fail_before_provider_calls(self):
        for options in ({"season":1},{"episode":2},{"video_identity":{"opensubtitles_hash":"a"*40}},
                        {"providers":["unknown"]},{"stream_id":"b"*32,"video_identity":{}}):
            with patch.object(subtitle_manager,"search_all_subtitles") as search:
                result=execution.execute({"schema_version":1,"operation":"subtitle_search","query":"chosen",**options})
                self.assertEqual(result["state"],"failed")
                search.assert_not_called()
        with patch("torrentio.load_stream",return_value={"stream":{"catalog_id":"tt123:1:2","video_identity":{}}}):
            with self.assertRaises(ValueError):
                subtitle_matching.video_identity({"stream_id":"b"*32,"imdb_id":"tt123","season":1,"episode":3})

    def test_torrentio_identity_read_never_resolves_a_stream(self):
        with patch("torrentio.load_stream",return_value={"stream":{"catalog_id":"tt123","video_identity":{"filename":"chosen.mkv","evidence_source":"torrentio_claims"}}}),patch("torrentio.resolve") as resolve:
            identity=subtitle_matching.video_identity({"stream_id":"b"*32,"imdb_id":"tt123"})
            self.assertEqual(identity["evidence_source"],"torrentio_claims")
            resolve.assert_not_called()

    def test_subdl_forwards_episode_file_and_does_not_fallback_to_another_identity(self):
        with patch.object(subtitle_manager,"load_config",return_value={"services":{"subdl":{"api_key":"private"}}}),patch.object(subtitle_manager.urllib.request,"urlopen",return_value=Response(b'{"subtitles":[]}')) as request:
            subtitle_manager.search_subdl("Title","tt123","en",season=0,episode=2,filename="chosen.mkv")
        self.assertIn("season_number=0&episode_number=2",request.call_args.args[0].full_url)
        self.assertIn("file_name=chosen.mkv",request.call_args.args[0].full_url)
        request.assert_called_once()


class FileTests(unittest.TestCase):
    def test_subsource_credential_is_not_sent_to_another_host_or_redirect(self):
        from urllib.request import Request
        from email.message import Message
        with patch.object(subtitle_files,"build_opener") as opener:
            opener.return_value.open.return_value=Response(SRT.encode())
            subtitle_files.fetch("https://example.invalid/subtitle.srt",{"X-API-Key":"private"})
            request=opener.return_value.open.call_args.args[0]
            self.assertFalse(request.has_header("X-api-key"))
        original=Request("https://api.subsource.net/download",headers={"X-API-Key":"private"})
        redirected=subtitle_files.SubtitleRedirects().redirect_request(original,None,302,"Found",Message(),"https://example.invalid/subtitle.srt")
        self.assertFalse(redirected.has_header("X-api-key"))

    def test_multi_file_archive_requires_selection_and_preserves_ass_bytes(self):
        buffer=io.BytesIO()
        with zipfile.ZipFile(buffer,"w") as archive:
            archive.writestr("folder/E01.ass",b"[Script Info]\n[Events]\n; styled subtitle")
            archive.writestr("folder/E02.srt",SRT.encode())
        with tempfile.TemporaryDirectory() as folder,patch.object(subtitle_files,"fetch",return_value=buffer.getvalue()):
            record={"provider":"subdl","download_url":"https://example.invalid/pack.zip"}
            result=subtitle_files.download(record,folder)
            self.assertEqual(result["state"],"needs_selection")
            self.assertEqual(list(Path(folder).iterdir()),[])
            result=subtitle_files.download(record,folder,"selected","folder/E01.ass")
            self.assertEqual(Path(result["files"][0]).read_bytes(),b"[Script Info]\n[Events]\n; styled subtitle")
            self.assertEqual(result["format"],"ass")
            with self.assertRaises(FileExistsError):
                subtitle_files.download(record,folder,"selected","folder/E01.ass")
            with self.assertRaises(ValueError):
                subtitle_files.download(record,folder,"other","missing.srt")

    def test_vtt_stays_vtt_and_no_automatic_timing_claim(self):
        data=b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nText\n"
        with tempfile.TemporaryDirectory() as folder,patch.object(subtitle_files,"fetch",return_value=data):
            result=subtitle_files.download({"download_url":"https://example.invalid/id"},folder,"chosen")
            self.assertEqual(Path(result["files"][0]).suffix,".vtt")
            self.assertEqual(Path(result["files"][0]).read_bytes(),data)
            self.assertEqual(result["timing_status"],"unknown")


class TimingTests(unittest.TestCase):
    def setUp(self):
        self.folder=tempfile.TemporaryDirectory();self.addCleanup(self.folder.cleanup)
        self.root=Path(self.folder.name)
        self.video=self.root/"video.mkv";self.video.touch()
        self.subtitle=self.root/"original.srt";self.subtitle.write_text(SRT,encoding="utf-8")
        self.reference=self.root/"reference.srt";self.reference.write_text(SRT,encoding="utf-8")

    def run_engine(self,code,**options):
        engine=self.root/"engine.py";engine.write_text(code,encoding="utf-8")
        with patch.object(subtitle_timing,"command",return_value=("alass",[sys.executable,str(engine)])):
            return subtitle_timing.synchronize(str(self.video) if "reference_subtitle_path" not in options else None,str(self.subtitle),**options)

    def test_whole_reference_adjustment_preserves_original_and_cues(self):
        result=self.run_engine("import sys;from pathlib import Path;s=Path(sys.argv[2]).read_text(encoding='utf-8');Path(sys.argv[3]).write_text(s.replace('00:00:10,000','00:00:11,000').replace('00:00:12,000','00:00:13,000'),encoding='utf-8')")
        self.assertTrue(result["success"])
        self.assertEqual(result["timing_status"],"adjusted_unverified")
        self.assertEqual(result["reference_scope"],"whole_reference")
        self.assertEqual(result["cue_count"],2)
        self.assertEqual(result["sampled_offsets_seconds"][0]["start_delta"],1)
        self.assertEqual(self.subtitle.read_text(encoding="utf-8"),SRT)

    def test_small_reference_subtitle_output_is_valid_without_arbitrary_1000_byte_gate(self):
        result=self.run_engine("import sys,shutil;shutil.copyfile(sys.argv[2],sys.argv[3])",reference_subtitle_path=str(self.reference))
        self.assertTrue(result["success"])
        self.assertEqual(result["reference_kind"],"subtitle")

    def test_srt_blank_lines_do_not_hide_dialogue_or_numeric_text(self):
        text = "1\n00:00:10,000 --> 00:00:12,000\n\n\na perspicacious woman.\n\n2\n00:00:13,000 --> 00:00:14,000\nfirst\n\n2024\n\n3\n00:00:15,000 --> 00:00:16,000\nlast\n"
        self.reference.write_text(text, encoding='utf-8')
        parsed = subtitle_timing.cues(self.reference)
        self.assertEqual([row[2] for row in parsed], ['a perspicacious woman.', 'first\n\n2024', 'last'])
        prepared = Path(subtitle_timing.alass_reference_copy(str(self.reference), self.root))
        self.assertEqual([row[:2] for row in subtitle_timing.cues(prepared)], [row[:2] for row in parsed])
        self.assertEqual([row[2] for row in subtitle_timing.cues(prepared)], ['a perspicacious woman.', 'first\n2024', 'last'])
        self.assertEqual(self.reference.read_text(encoding='utf-8'), text)

    def test_alass_receives_strict_reference_copy_and_original_is_preserved(self):
        original = "1\n00:00:10,000 --> 00:00:12,000\n\n\nreference dialogue\n\n2\n00:00:13,000 --> 00:00:14,000\n\n\n"
        self.reference.write_text(original, encoding='utf-8')
        # A strict engine rejects blank payloads or blank lines inside a cue.
        engine = "import sys,shutil;from pathlib import Path;s=Path(sys.argv[1]).read_text(encoding='utf-8');assert s=='1\\n00:00:10,000 --> 00:00:12,000\\nreference dialogue\\n';shutil.copyfile(sys.argv[2],sys.argv[3])"
        result = self.run_engine(engine, reference_subtitle_path=str(self.reference))
        self.assertTrue(result['success'])
        self.assertEqual(self.reference.read_text(encoding='utf-8'), original)
        self.assertEqual(self.subtitle.read_text(encoding='utf-8'), SRT)

    def test_blank_line_cannot_hide_candidate_text_changes(self):
        self.subtitle.write_text("1\n00:00:10,000 --> 00:00:12,000\nfirst\n\nhidden\n", encoding='utf-8')
        result = self.run_engine("import sys;from pathlib import Path;s=Path(sys.argv[2]).read_text(encoding='utf-8');Path(sys.argv[3]).write_text(s.replace('hidden','changed'),encoding='utf-8')")
        self.assertEqual(result['error']['code'], 'invalid_sync_output')

    def test_engine_failure_cannot_turn_an_output_into_success(self):
        result=self.run_engine("import sys,shutil;shutil.copyfile(sys.argv[2],sys.argv[3]);sys.exit(1)")
        self.assertEqual(result["state"],"failed")
        self.assertFalse((self.root/"original.synced.srt").exists())

    def test_existing_output_and_both_references_rejected_before_engine(self):
        existing=self.root/"original.synced.srt";existing.write_text("user file")
        with patch.object(subtitle_timing,"command") as engine:
            with self.assertRaises(ValueError):
                subtitle_timing.synchronize(str(self.video),str(self.subtitle))
            with self.assertRaises(ValueError):
                subtitle_timing.synchronize(str(self.video),str(self.subtitle),str(self.root/"new.srt"),reference_subtitle_path=str(self.reference))
            engine.assert_not_called()
        self.assertEqual(existing.read_text(),"user file")

    def test_changed_text_is_rejected(self):
        result=self.run_engine("import sys;from pathlib import Path;Path(sys.argv[3]).write_text('1\\n00:00:10,000 --> 00:00:12,000\\nwrong text\\n')")
        self.assertEqual(result["error"]["code"],"invalid_sync_output")
        self.assertFalse((self.root/"original.synced.srt").exists())

    def test_alass_trimmed_line_end_padding_restores_original_bytes_except_times(self):
        original="1\r\n00:00:10,000 --> 00:00:12,000\r\n<i>نص عربي</i> \t\r\n  سطر ثانٍ\r\n"
        self.subtitle.write_bytes(original.encode('utf-16'))
        engine="import re,sys;from pathlib import Path;s=Path(sys.argv[2]).read_text(encoding='utf-16');s=re.sub(r'[ \\t]+(?=\\n|$)','',s);s=s.replace('00:00:10,000','00:00:11,000').replace('00:00:12,000','00:00:13,000');Path(sys.argv[3]).write_text(s,encoding='utf-8')"
        result=self.run_engine(engine)
        self.assertTrue(result['success'])
        expected=original.replace('00:00:10,000','00:00:11,000').replace('00:00:12,000','00:00:13,000')
        self.assertEqual(Path(result['output_file']).read_bytes(),expected.encode('utf-16'))
        self.assertEqual(self.subtitle.read_bytes(),original.encode('utf-16'))

    def test_alass_padding_tolerance_does_not_allow_content_or_layout_changes(self):
        pairs=[('كلمة أخرى','كلمةأخرى'),('كلمة  أخرى','كلمة أخرى'),
               ('سطر\nتكملة','سطر تكملة'),('سطر\n  تكملة','سطر\nتكملة'),
               ('<i>نص</i>','نص'),('نص\u00a0\nآخر','نص\nآخر'),
               ('نص\u200f','نص'),('نص','نص آخر')]
        for original,adjusted in pairs:
            with self.subTest(original=original,adjusted=adjusted):
                self.assertFalse(subtitle_timing.cue_text_matches(original,adjusted,'alass'))
        self.assertFalse(subtitle_timing.cue_text_matches('نص \nآخر','نص\nآخر','ffsubsync'))

    def test_alass_word_spacing_change_with_same_cue_count_is_rejected(self):
        result=self.run_engine("import sys;from pathlib import Path;s=Path(sys.argv[2]).read_text(encoding='utf-8');Path(sys.argv[3]).write_text(s.replace('ترجمة تجريبية','ترجمةتجريبية'),encoding='utf-8')")
        self.assertEqual(result['error']['code'],'invalid_sync_output')
        self.assertFalse((self.root/'original.synced.srt').exists())
        self.assertEqual(self.subtitle.read_text(encoding='utf-8'),SRT)

    def test_numeric_dialogue_is_content_not_a_cue_number(self):
        self.subtitle.write_text("1\n00:00:10,000 --> 00:00:12,000\n2024\n",encoding="utf-8")
        self.assertEqual(subtitle_timing.cues(self.subtitle)[0][2],"2024")
        result=self.run_engine("import sys;from pathlib import Path;s=Path(sys.argv[2]).read_text();Path(sys.argv[3]).write_text(s.replace('2024','2025'))")
        self.assertEqual(result["error"]["code"],"invalid_sync_output")

    def test_reference_stream_cannot_be_silently_ignored_by_alass(self):
        with patch.object(subtitle_timing,"command") as command:
            with self.assertRaises(ValueError):
                subtitle_timing.synchronize(str(self.video),str(self.subtitle),reference_stream="s:0",tool="alass")
            command.assert_not_called()

    def test_ass_styles_and_event_text_survive(self):
        self.subtitle=self.root/"original.ass"
        ass="[Script Info]\nTitle: Styled\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize\nStyle: Default,Arial,20\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:10.00,0:00:12.00,Default,,0,0,0,,{\\i1}ترجمة{\\i0}\n"
        self.subtitle.write_text(ass,encoding="utf-8")
        result=self.run_engine("import sys,shutil;shutil.copyfile(sys.argv[2],sys.argv[3])")
        self.assertTrue(result["success"])
        self.assertEqual(Path(result["output_file"]).read_text(encoding="utf-8"),ass)

    def test_only_timing_is_transferred_even_if_engine_reserializes_ass_styles(self):
        self.subtitle=self.root/"original.ass"
        ass="[Script Info]\nTitle: Styled\n[V4+ Styles]\nStyle: Default,MyFont,30\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:10.00,0:00:12.00,Default,,0,0,0,,Text\n"
        self.subtitle.write_text(ass,encoding="utf-8")
        result=self.run_engine("import sys;from pathlib import Path;s=Path(sys.argv[2]).read_text(encoding='utf-8');Path(sys.argv[3]).write_text(s.replace('Style: Default,MyFont,30','Style: Default,OtherFont,10').replace('0:00:10.00','0:00:11.00').replace('0:00:12.00','0:00:13.00'),encoding='utf-8')")
        self.assertTrue(result["success"])
        output=Path(result["output_file"]).read_text(encoding="utf-8")
        self.assertIn("Style: Default,MyFont,30",output)
        self.assertIn("0:00:11.00,0:00:13.00",output)

    def test_retiming_preserves_utf16_and_line_endings(self):
        self.subtitle.write_bytes(SRT.replace("\n","\r\n").encode("utf-16"))
        result=self.run_engine("import sys;from pathlib import Path;s=Path(sys.argv[2]).read_text(encoding='utf-16');Path(sys.argv[3]).write_text(s,encoding='utf-8')")
        self.assertTrue(result["success"])
        self.assertEqual(Path(result["output_file"]).read_bytes(),self.subtitle.read_bytes())

    def test_timeout_reaps_engine_and_its_child(self):
        pidfile=self.root/"child.pid"
        code=f"import subprocess,sys,time;from pathlib import Path;p=subprocess.Popen([sys.executable,'-c','import time;time.sleep(300)']);Path({str(pidfile)!r}).write_text(str(p.pid));time.sleep(300)"
        result=self.run_engine(code,timeout_seconds=1)
        self.assertEqual(result["error"]["code"],"sync_timeout")
        pid=pidfile.read_text()
        if os.name=="nt":
            check="import ctypes,sys;k=ctypes.windll.kernel32;k.OpenProcess.restype=ctypes.c_void_p;h=k.OpenProcess(0x100000,False,int(sys.argv[1]));sys.exit(0 if not h or k.WaitForSingleObject(ctypes.c_void_p(h),0)==0 else 1)"
            self.assertEqual(subprocess.run([sys.executable,"-c",check,pid],timeout=5).returncode,0)

    def test_constant_shift_preserves_text_encoding_and_uses_no_engine(self):
        original=SRT.replace("\n","\r\n").encode("utf-16")
        self.subtitle.write_bytes(original)
        with patch.object(subtitle_timing,"command",side_effect=AssertionError("No engine needed")):
            result=subtitle_timing.shift(str(self.subtitle),-1.25)
        output=Path(result["output_file"])
        self.assertEqual(self.subtitle.read_bytes(),original)
        self.assertEqual(output.read_bytes(),original.decode("utf-16").replace("00:00:10,000","00:00:08,750").replace("00:00:12,000","00:00:10,750").replace("00:10:00,000","00:09:58,750").replace("00:10:02,000","00:10:00,750").encode("utf-16"))
        self.assertEqual(result["timing_status"],"adjusted_unverified")
        with self.assertRaises(ValueError):
            subtitle_timing.shift(str(self.subtitle),1)

    def test_constant_shift_rejects_invalid_or_negative_times_without_writes(self):
        for offset in (True,"1",float("nan"),float("inf"),3601,-11):
            with self.subTest(offset=offset),self.assertRaises(ValueError):
                subtitle_timing.shift(str(self.subtitle),offset)
        self.assertFalse((self.root/"original.shifted.srt").exists())

    def test_constant_shift_keeps_ass_styles_and_dialogue(self):
        path=self.root/"styled.ass"
        original="[Script Info]\nTitle: Styled\n[V4+ Styles]\nStyle: Default,MyFont,30\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:10.00,0:00:12.00,Default,,0,0,0,,{\\i1}ترجمة{\\i0}\n"
        path.write_text(original,encoding="utf-8")
        result=subtitle_timing.shift(str(path),2.5)
        self.assertEqual(Path(result["output_file"]).read_text(encoding="utf-8"),original.replace("0:00:10.00","0:00:12.50").replace("0:00:12.00","0:00:14.50"))

    def test_encoding_repair_recovers_arabic_preserving_bom_styles_times_and_original(self):
        source=self.root/"broken.ass"
        correct="[Events]\r\nFormat: Layer, Start, End, Style, Text\r\nDialogue: 0,0:00:10.00,0:00:12.00,Default,{\\i1}سلام{\\i0}\r\n"
        broken=correct.encode("utf-8").decode("cp1252")
        original=b"\xef\xbb\xbf"+broken.encode("utf-8")
        source.write_bytes(original)
        result=subtitle_encoding.repair(str(source))
        self.assertEqual(Path(result["output_file"]).read_bytes(),b"\xef\xbb\xbf"+correct.encode("utf-8"))
        self.assertEqual(source.read_bytes(),original)
        self.assertFalse(result["timing_changed"])
        with self.assertRaises(ValueError):subtitle_encoding.repair(str(source))
        self.assertEqual(subtitle_encoding.recover("\u00d9\u0081"),"ف")

    def test_encoding_diagnosis_does_not_change_download_and_refuses_uncertain_repairs(self):
        broken=SRT.replace("ترجمة تجريبية","سلام").replace("السطر الثاني","سلام").encode("utf-8").decode("cp1252").encode("utf-8")
        with patch.object(subtitle_files,"fetch",return_value=broken):
            result=subtitle_files.download({"download_url":"https://example.invalid/id"},self.root,"downloaded")
        self.assertEqual(result["encoding_status"],"suspected_mojibake")
        self.assertEqual(Path(result["files"][0]).read_bytes(),broken)
        for text in (SRT,"François","plain English", "Ã broken"):
            with self.subTest(text=text),self.assertRaises(ValueError):subtitle_encoding.recover(text)
        with self.assertRaises(ValueError):subtitle_encoding.repair(str(self.subtitle))
        self.assertFalse((self.root/"original.encoding-fixed.srt").exists())


if __name__=="__main__":
    unittest.main()
