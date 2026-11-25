"""Offline contract/regression tests: no provider requests, downloads, or players."""
import ast
import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import types
import unittest
import shutil
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[1]
SKILL = ROOT / "skills" / "torrentx"
sys.path.insert(0, str(SKILL))
import ai_assistant
import download_execution
import execution


class ExecutionTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.environment = patch.dict(os.environ, {"TORRENTX_CONFIG_DIR": self.temp.name})
        self.environment.start()
        self.addCleanup(self.environment.stop)
        self.manager = types.ModuleType("debrid_manager")
        self.manager.load_config = Mock(return_value={"default_service": "none", "default_downloader": "aria2"})
        self.manager.api_request = Mock(side_effect=AssertionError("Unexpected cloud API request"))
        self.manager.send_to_downloader = Mock(return_value={"success": True, "downloader": "Aria2"})
        self.manager.stream_to_player = Mock(return_value={"success": True, "player": "MPV"})
        self.manager.probe_streams = Mock(side_effect=AssertionError("Execution must not inspect media"))
        self.subtitles = types.ModuleType("subtitle_manager")
        self.subtitles.search_all_subtitles = Mock(return_value={"sources": {"test": {"success": True}}, "ranked_subtitles": []})
        self.subtitles.download_subtitle_file = Mock(return_value={"success": True, "files": ["selected.ar.srt"]})
        self.subtitles.sync_subtitle_with_autosubsync = Mock(return_value={"success": True, "output_file": "selected.synced.srt"})
        self.modules = patch.dict(sys.modules, {"debrid_manager": self.manager, "subtitle_manager": self.subtitles})
        self.modules.start()
        self.addCleanup(self.modules.stop)

    def request(self, operation, **fields):
        return {"schema_version": 1, "operation": operation, **fields}

    def direct(self, **fields):
        return self.request("download", reference={"kind": "https", "uri": "https://example.invalid/chosen.mkv"}, **fields)

    def magnet(self, **fields):
        return self.request("download", reference={"kind": "magnet", "uri": "magnet:?xt=urn:btih:" + "a" * 40}, **fields)

    def assert_no_side_effects(self):
        for callback in (self.manager.api_request, self.manager.send_to_downloader, self.manager.stream_to_player,
                         self.subtitles.search_all_subtitles, self.subtitles.download_subtitle_file,
                         self.subtitles.sync_subtitle_with_autosubsync):
            callback.assert_not_called()

    def test_prose_never_selects_an_action(self):
        for prose in ("Lord of the Rings via rd", "وش أفضل فلم في 2024؟", "حمل موسم كامل", "Star Wars Paramount ara",
                      "$(Write-Output malicious)", "شغل آخر ملف", "لا تحمل أي شيء"):
            with self.subTest(prose=prose):
                _, output = ai_assistant.execute_user_action(prose)
                self.assertEqual(json.loads(output)["state"], "needs_agent_decision")
        self.assert_no_side_effects()

    def test_subtitle_shift_is_an_independent_action(self):
        source=Path(self.temp.name)/"chosen.srt"
        source.write_text("1\n00:00:10,000 --> 00:00:12,000\nترجمة\n",encoding="utf-8")
        result=execution.execute(self.request("subtitle_shift",subtitle_path=str(source),offset_seconds=-2))
        self.assertEqual(result["state"],"completed")
        self.assertIn("00:00:08,000",Path(result["output_file"]).read_text(encoding="utf-8"))
        self.assert_no_side_effects()

    def test_subtitle_encoding_repair_does_not_fetch_or_change_timing(self):
        source=Path(self.temp.name)/"broken.srt"
        text="1\n00:00:10,000 --> 00:00:12,000\nسلام\n"
        source.write_text(text.encode("utf-8").decode("cp1252"),encoding="utf-8")
        result=execution.execute(self.request("subtitle_repair_encoding",subtitle_path=str(source)))
        self.assertEqual(result["state"],"completed")
        self.assertEqual(Path(result["output_file"]).read_text(encoding="utf-8"),text)
        self.assert_no_side_effects()

    def test_invalid_fields_fail_before_backends(self):
        for request in (self.direct(title="Guess a movie"), self.direct(download={"rd": True}),
                        self.direct(selection={"episode": 1}), self.request("search", query="movie"),
                        {"schema_version": True, "operation": "download"}, self.direct(download={"client": "unknown"}),
                        self.direct(selection={"all_media": True}), self.direct(download={"service": "realdebrid"}),
                        self.request("download", reference={"kind": "provider_transfer", "id": "owned"}, download={"service": "none"}),
                        self.request("subtitle_search", query="selected", language=["ar"])):
            self.assertEqual(execution.execute(request)["state"], "failed")
        self.assert_no_side_effects()

    def test_download_does_only_download(self):
        result = execution.execute(self.direct(filename="Lord.480p.BDRip.mkv"))
        self.assertEqual(result["state"], "submitted")
        self.assertFalse(result["completion_confirmed"])
        self.manager.send_to_downloader.assert_called_once_with("https://example.invalid/chosen.mkv", downloader="aria2", output_dir=None, file_name="Lord.480p.BDRip.mkv")
        self.manager.probe_streams.assert_not_called()
        self.manager.stream_to_player.assert_not_called()
        self.subtitles.search_all_subtitles.assert_not_called()
        self.assertNotIn("Studio Master", json.dumps(result))
        self.assertNotIn("1080p", json.dumps(result))

    def test_failed_downloader_is_not_success(self):
        self.manager.send_to_downloader.return_value = {"success": False, "error": "SECRET signed url"}
        result = execution.execute(self.direct())
        self.assertEqual(result["state"], "failed")
        self.assertNotIn("SECRET", json.dumps(result))

    def test_default_download_settings_are_user_settings(self):
        self.manager.load_config.return_value = {"default_service": "none", "default_downloader": "idm"}
        execution.execute(self.direct())
        self.assertEqual(self.manager.send_to_downloader.call_args.kwargs["downloader"], "idm")

    def test_status_is_read_only_and_does_not_claim_completion(self):
        result = execution.execute(self.direct())
        self.manager.send_to_downloader.reset_mock()
        status = execution.execute(self.request("status", job_id=result["job_id"]))
        self.assertEqual(status["state"], "submitted")
        self.assertFalse(status["completion_confirmed"])
        self.assert_no_side_effects()
        for path in Path(self.temp.name).rglob("*.json"):
            self.assertNotIn("example.invalid", path.read_text(encoding="utf-8"))

    def test_status_rejects_traversal_and_unknown_job(self):
        for identifier in ("../debrid", "0" * 32):
            self.assertEqual(execution.execute(self.request("status", job_id=identifier))["state"], "failed")
        self.assert_no_side_effects()

    def test_unwritable_store_prevents_external_action(self):
        with patch.object(execution, "write_json", side_effect=PermissionError("read only")):
            self.assertEqual(execution.execute(self.direct())["state"], "failed")
        self.assert_no_side_effects()

    def test_play_is_independent_and_uses_exact_input(self):
        result = execution.execute(self.request("play", media="https://example.invalid/$(literal).mkv", player="mpv"))
        self.assertEqual(result["state"], "submitted")
        self.manager.stream_to_player.assert_called_once_with("https://example.invalid/$(literal).mkv", None, "mpv")
        self.manager.send_to_downloader.assert_not_called()
        self.subtitles.search_all_subtitles.assert_not_called()

    def test_missing_player_is_failure(self):
        self.manager.stream_to_player.return_value = {"error": True}
        self.assertEqual(execution.execute(self.request("play", media="https://example.invalid/file"))["state"], "failed")

    def test_play_passes_only_explicit_multiple_subtitles_and_retains_acknowledgement(self):
        paths=[]
        for name in ('selected-ar.srt','selected-en.srt'):
            path=Path(self.temp.name)/name;path.write_text('selected');paths.append(str(path))
        self.manager.stream_to_player.return_value={'success':True,'player':'MPV','process_id':1234,
            'submitted_subtitle_paths':paths,'subtitle_count':2,'playback_confirmed':False}
        result=execution.execute(self.request('play',media='https://example.invalid/exact',subtitle_paths=paths,default_subtitle_path=paths[1],title='Exact choice'))
        self.manager.stream_to_player.assert_called_once_with('https://example.invalid/exact',None,None,subtitle_paths=paths,title='Exact choice',default_subtitle_path=paths[1])
        self.assertEqual(result['subtitle_count'],2);self.assertFalse(result['playback_confirmed'])
        self.subtitles.search_all_subtitles.assert_not_called();self.subtitles.sync_subtitle_with_autosubsync.assert_not_called()
        self.manager.send_to_downloader.assert_not_called()

    def test_play_rejects_conflicting_subtitle_fields_before_any_action(self):
        path=Path(self.temp.name)/'chosen.srt';path.write_text('selected')
        value=execution.execute(self.request('play',media='https://example.invalid/exact',subtitle_path=str(path),subtitle_paths=[str(path)]))
        self.assertEqual(value['state'],'failed');self.assert_no_side_effects()

    def test_subtitle_search_does_not_download_or_play(self):
        result = execution.execute(self.request("subtitle_search", query="An exact release name"))
        self.assertEqual(result["state"], "completed")
        self.subtitles.download_subtitle_file.assert_not_called()
        self.subtitles.sync_subtitle_with_autosubsync.assert_not_called()
        self.manager.send_to_downloader.assert_not_called()
        self.manager.stream_to_player.assert_not_called()

    def test_partial_subtitle_sources_remain_partial(self):
        self.subtitles.search_all_subtitles.return_value = {"sources": {"a": {"success": True}, "b": {"error": True}}}
        self.assertEqual(execution.execute(self.request("subtitle_search", query="selected"))["state"], "partial")

    def test_subtitle_download_does_not_sync(self):
        result = execution.execute(self.request("subtitle_download", subtitle={"provider": "subdl", "download_url": "https://example.invalid/sub"}, output_dir=self.temp.name, basename="../chosen"))
        self.assertEqual(result["state"], "completed")
        self.assertNotIn("/", self.subtitles.download_subtitle_file.call_args.args[2])
        self.subtitles.sync_subtitle_with_autosubsync.assert_not_called()
        self.manager.send_to_downloader.assert_not_called()

    def test_sync_requires_both_explicit_existing_files(self):
        video, subtitle = Path(self.temp.name) / "v.mkv", Path(self.temp.name) / "s.srt"
        video.touch(); subtitle.touch()
        with patch('subtitle_timing.synchronize', return_value={"success": True, "state": "completed"}) as synchronize:
            result = execution.execute(self.request("subtitle_sync", video_path=str(video), subtitle_path=str(subtitle)))
        self.assertEqual(result["state"], "completed")
        synchronize.assert_called_once_with(str(video), str(subtitle), None, prior_sync_seconds=0)
        self.manager.send_to_downloader.assert_not_called()
        self.subtitles.search_all_subtitles.assert_not_called()

    def test_cloud_multi_file_requires_agent_selection(self):
        self.manager.load_config.return_value = {"default_service": "realdebrid"}
        self.manager.api_request.side_effect = [{"id": "owned-id"}, {"status": "waiting_files_selection", "files": [{"id": 1, "path": "/E01.mkv"}, {"id": 2, "path": "/E02.mkv"}]}]
        result = execution.execute(self.magnet())
        self.assertEqual(result["state"], "needs_selection")
        self.assertEqual(len(result["files"]), 2)
        self.assertEqual(self.manager.api_request.call_count, 2)
        self.manager.send_to_downloader.assert_not_called()

    def test_cloud_selection_exactly_matches_agent_paths(self):
        self.manager.load_config.return_value = {"default_service": "realdebrid"}
        self.manager.api_request.side_effect = [{"id": "owned-id"}, {"status": "waiting_files_selection", "files": [{"id": 1, "path": "/E01.mkv"}, {"id": 2, "path": "/E02.mkv"}]}, {}]
        result = execution.execute(self.magnet(selection={"paths": ["E02.mkv"]}))
        self.assertEqual(result["state"], "waiting_provider")
        self.assertEqual(self.manager.api_request.call_args.kwargs["data"], {"files": "2"})
        self.manager.send_to_downloader.assert_not_called()

    def test_resume_cloud_transfer_does_not_add_another_magnet(self):
        self.manager.api_request.side_effect = [{"status": "downloaded", "files": [{"id": 1, "path": "chosen.mkv", "selected": 1}], "links": ["provider-link"]}, {"download": "https://example.invalid/direct"}]
        result = execution.execute(self.request("download", reference={"kind": "provider_transfer", "id": "owned-id"}))
        self.assertEqual(result["state"], "submitted")
        self.assertEqual(self.manager.api_request.call_args_list[0].args[0], "torrents/info/owned-id")
        self.manager.probe_streams.assert_not_called()

    def test_cloud_status_never_submits_downloads(self):
        path = Path(self.temp.name) / "torrentx-execution" / ("a" * 32 + ".json")
        path.parent.mkdir()
        path.write_text(json.dumps({"result": {"state": "waiting_provider", "transfer_id": "owned-id"}}))
        self.manager.api_request.side_effect = [{"status": "downloaded", "files": []}]
        result = execution.execute(self.request("status", job_id="a" * 32))
        self.assertEqual(result["state"], "provider_ready")
        self.manager.send_to_downloader.assert_not_called()
        self.assertEqual(self.manager.api_request.call_count, 1)

    def test_p2p_does_not_silently_download_a_pack_for_one_file(self):
        result = execution.execute(self.magnet(selection={"paths": ["E01.mkv"]}))
        self.assertEqual(result["state"], "needs_selection")
        self.manager.send_to_downloader.assert_not_called()

    def test_p2p_whole_pack_requires_explicit_selection(self):
        result = execution.execute(self.magnet(selection={"all_media": True}))
        self.assertEqual(result["state"], "submitted")
        self.assertEqual(self.manager.send_to_downloader.call_args.kwargs["downloader"], "qbittorrent")

    def test_malformed_backend_output_stays_structured(self):
        self.manager.api_request.side_effect = [{"error": True, "message": "SECRET"}]
        self.manager.load_config.return_value = {"default_service": "realdebrid"}
        result = execution.execute(self.magnet())
        self.assertEqual(result["state"], "failed")
        self.assertNotIn("SECRET", json.dumps(result))


class EntryPointTests(unittest.TestCase):
    def cli(self, payload, *args, cwd=None):
        return subprocess.run([sys.executable, str(SKILL / "ai_assistant.py"), *args], input=payload, capture_output=True, text=True, encoding="utf-8", cwd=cwd, timeout=10)

    def test_invalid_json_returns_one_json_object(self):
        result = self.cli("حمل فيلم Lord $(something)")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(json.loads(result.stdout)["state"], "failed")

    def test_command_request_conflict_is_rejected(self):
        result = self.cli(json.dumps({"schema_version": 1, "operation": "play", "media": "https://example.invalid/f"}), "download")
        self.assertEqual(result.returncode, 1)
        self.assertIn("conflicts", json.loads(result.stdout)["error"]["message"])

    def test_installed_location_is_independent_of_working_directory(self):
        with tempfile.TemporaryDirectory() as home:
            result = self.cli(json.dumps({"schema_version": 1, "operation": "status", "job_id": "../key"}), cwd=home)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(json.loads(result.stdout)["error"]["message"], "Invalid job_id")

    def test_all_python_files_parse(self):
        for path in SKILL.glob("*.py"):
            ast.parse(path.read_text(encoding="utf-8-sig"), filename=str(path))

    def test_real_entry_point_from_each_agent_skill_location(self):
        for folder in (".agents/skills/torrentx", ".claude/skills/torrentx", ".gemini/config/skills/torrentx"):
            with self.subTest(folder=folder), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                installed = root / folder
                installed.mkdir(parents=True)
                for name in ("ai_assistant.py", "execution.py", "download_execution.py", "debrid_providers.py", "runtime_config.py"):
                    shutil.copy2(SKILL / name, installed / name)
                record_dir = root / "config" / "torrentx-execution"
                record_dir.mkdir(parents=True)
                (record_dir / ("b" * 32 + ".json")).write_text(json.dumps({"operation": "download", "result": {"state": "submitted", "completion_confirmed": False}}))
                request_path = root / "status request.json"
                request_path.write_text(json.dumps({"schema_version": 1, "operation": "status", "job_id": "b" * 32}))
                process = subprocess.run([sys.executable, str(installed / "ai_assistant.py"), "status", "--request", str(request_path)],
                                         cwd=root, env=dict(os.environ, TORRENTX_CONFIG_DIR=str(root / "config")),
                                         capture_output=True, text=True, encoding="utf-8", timeout=10)
                self.assertEqual(process.returncode, 0, process.stderr)
                response = json.loads(process.stdout)
                self.assertEqual(response["state"], "submitted")
                self.assertFalse(response["completion_confirmed"])

    def test_backend_diagnostics_do_not_pollute_json_stdout(self):
        with tempfile.TemporaryDirectory() as temporary:
            request_path = Path(temporary) / "request.json"
            request_path.write_text(json.dumps({"schema_version": 1, "operation": "download", "reference": {"kind": "https", "uri": "https://example.invalid/selected"}}))
            manager = types.ModuleType("debrid_manager")
            manager.load_config = lambda: {"default_downloader": "aria2"}
            def submit(*args, **kwargs):
                print("backend diagnostic")
                return {"success": True, "downloader": "Aria2"}
            manager.send_to_downloader = submit
            output, diagnostics = io.StringIO(), io.StringIO()
            with patch.dict(sys.modules, {"debrid_manager": manager}), patch.dict(os.environ, {"TORRENTX_CONFIG_DIR": temporary}), contextlib.redirect_stdout(output), contextlib.redirect_stderr(diagnostics):
                exit_code = ai_assistant.main(["download", "--request", str(request_path)])
            self.assertEqual(exit_code, 0)
            self.assertEqual(json.loads(output.getvalue())["state"], "submitted")
            self.assertIn("backend diagnostic", diagnostics.getvalue())

    def test_original_tools_and_guides_are_available_in_skill(self):
        policy = (SKILL / "SKILL.md").read_text(encoding="utf-8")
        self.assertIn("Use the connected MCP tools directly", policy)
        self.assertIn("inspect_torrent", policy)
        self.assertIn("anime.md", policy)
        self.assertNotIn("SINGLE-COMMAND PROTOCOL", policy)
        self.assertNotIn("DO NOT** call MCP", policy)


if __name__ == "__main__":
    unittest.main()
