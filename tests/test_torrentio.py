"""Controlled Torrentio contracts. No paid account, resolver calls or download."""
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import time
import types
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "skills" / "torrentx"))
import torrentio
import execution
from runtime_config import write_json

HASH = "a" * 40
SECRET = "test-secret-not-real"


class Response:
    def __init__(self, body=None, status=200, location=None, chunks=None):
        self.body, self.status_code = body, status
        self.headers = {"Location": location} if location else {}
        self.chunks = chunks
        self.closed = False
    def __enter__(self):
        return self
    def __exit__(self, *args):
        self.closed = True
    def iter_content(self, _):
        yield from self.chunks if self.chunks is not None else [json.dumps(self.body).encode()]


def raw(service="torbox", cached=True, index=7):
    return {"name": f"[{'TB+' if cached else 'TB download'}] Torrentio\n4k",
            "title": "Chosen release 2160p REMUX", "behaviorHints": {"filename": "chosen.mkv"},
            "url": f"https://torrentio.strem.fun/resolve/{service}/{SECRET}/{HASH}/null/{index}/chosen.mkv"}


class TorrentioTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.environment = patch.dict(os.environ, {"TORRENTX_CONFIG_DIR": self.temp.name})
        self.environment.start()
        self.addCleanup(self.environment.stop)
        self.session = Mock()
    def call(self, operation="torrentio_streams", **fields):
        return torrentio.execute({"schema_version": 1, "operation": operation, **fields}, self.session)
    def listing(self, items=None, **fields):
        self.session.get.return_value = Response({"streams": [raw()] if items is None else items})
        return self.call(media_type="anime", id="kitsu:123:2", **fields)
    def token(self):
        return self.listing()["streams"][0]["stream_id"]
    def config(self, name, body):
        write_json(Path(self.temp.name) / name, body)

    def test_existing_rd_configuration_and_all_other_services_use_torrentio(self):
        for service in sorted(torrentio.SERVICES):
            with self.subTest(service=service):
                self.config("debrid.json", {"default_service": service, "services": {service: {"api_key": SECRET}}})
                result = self.listing()
                self.assertEqual(result["state"], "completed")
                self.assertEqual(self.session.get.call_args.kwargs["headers"],
                                 {"User-Agent": "Mozilla/5.0", "Accept": "application/json"})
                self.assertIn(f"/{service}={SECRET}/stream/anime/kitsu:123:2.json", self.session.get.call_args.args[0])
                self.assertNotIn(SECRET, json.dumps(result))

    def test_legacy_rd_file_remains_supported(self):
        self.config("realdebrid.json", {"api_key": SECRET})
        self.listing()
        self.assertIn("/realdebrid=" + SECRET, self.session.get.call_args.args[0])

    def test_p2p_without_an_account_preserves_exact_file_identity(self):
        result = self.listing([{"infoHash": HASH, "fileIdx": 5, "title": "chosen"}])
        stream = result["streams"][0]
        self.assertEqual(stream["transport"], "p2p")
        self.assertEqual(stream["file_index"], 5)
        self.assertEqual(stream["reference"]["info_hash_v1"], HASH)
        self.assertFalse(result["verified_streams"])
        self.assertEqual(self.session.get.call_args.kwargs["headers"],
                         {"User-Agent": "Mozilla/5.0", "Accept": "application/json"})
        self.assertEqual(self.call("resolve_stream", stream_id=stream["stream_id"])["state"], "p2p_required")
        self.assertIn("/stream/anime/", self.session.get.call_args.args[0])

    def test_sidecars_become_exact_references_not_localhost_fetches(self):
        item = {"infoHash":HASH,"fileIdx":5,"title":"chosen","behaviorHints":{"videoHash":"1234567890abcdef","videoSize":123456,"filename":"chosen.mkv","bingeGroup":"torrentio|group"},
                "subtitles":[{"id":"9","lang":"ara","url":f"http://localhost:11470/{HASH}/9/chosen.ar.ass"},
                             {"id":"10","lang":"eng","url":f"http://localhost:11470/{'b'*40}/10/wrong.srt"},
                             {"id":"11","lang":"eng","url":"https://example.invalid/private?token=secret"}]}
        result = self.listing([item])["streams"][0]
        self.assertEqual(len(result["sidecar_subtitles"]),1)
        subtitle=result["sidecar_subtitles"][0]
        self.assertEqual(subtitle["file_id"],9)
        self.assertEqual(subtitle["format"],"ass")
        self.assertEqual(subtitle["reference"]["info_hash_v1"],HASH)
        self.assertEqual(subtitle["language_evidence"],"torrentio_filename_inference")
        self.assertEqual(subtitle["timing_status"],"unknown")
        self.assertEqual(result["video_identity"]["opensubtitles_hash"],"1234567890abcdef")
        self.assertEqual(result["binge_group"],"torrentio|group")
        self.assertNotIn("localhost",json.dumps(result))
        self.session.get.assert_called_once()

    def test_unreported_sidecars_are_not_claimed_absent_and_hash_is_not_torrent_hash(self):
        item=raw();item["behaviorHints"]["videoHash"]=HASH
        value=self.listing([item])["streams"][0]
        self.assertEqual(value["sidecar_subtitles_status"],"not_reported")
        self.assertNotIn("opensubtitles_hash",value["video_identity"])

    def test_discovery_never_resolves_and_returns_no_signed_urls(self):
        result = self.listing()
        stream = result["streams"][0]
        self.assertEqual(stream["cache_status"], "claimed_cached")
        self.assertEqual(stream["evidence_source"], "torrentio_claims")
        self.assertTrue(stream["resolution_may_enqueue"])
        self.assertNotIn("/resolve/", json.dumps(result))
        self.assertNotIn(SECRET, json.dumps(result))
        self.session.get.assert_called_once()
        self.assertFalse(self.session.get.call_args.kwargs["allow_redirects"])

    def test_exact_and_rounded_sizes_keep_their_evidence_and_precision(self):
        entry=raw();entry['behaviorHints']['videoSize']=9007199254740993
        result=self.listing([entry])['streams'][0]
        self.assertEqual(result['size_bytes'],9007199254740993)
        self.assertEqual(result['size_evidence'],'torrentio_video_size_claim')
        entry=raw();entry['title']+='\n👤 17 💾 20 GB ⚙️ Nyaa'
        result=self.listing([entry])['streams'][0]
        self.assertNotIn('size_bytes',result)
        self.assertEqual(result['seeders'],17)
        self.assertLess(result['size_bytes_range']['min'],20*1024**3)
        self.assertGreater(result['size_bytes_range']['max'],20*1024**3)
        self.assertEqual(result['size_evidence'],'torrentio_display_rounded_binary')

    def test_private_candidates_are_not_truncated_or_registered_before_filtering(self):
        self.session.get.return_value=Response({'streams':[raw(index=i) for i in range(6)]})
        result=self.call('torrentio_candidates',media_type='movie',id='tt123',limit=1)
        self.assertEqual(len(result['streams']),6)
        self.assertNotIn('stream_id',result['streams'][0]['stream'])
        self.assertFalse((Path(self.temp.name)/'torrentx-streams').exists())
        self.session.get.assert_called_once()
        chosen=result['streams'][4]
        registered=self.call('register_streams',streams=[chosen],metadata={'filter_summary':{'input':6,'matched':1,'returned':1}})
        self.assertEqual(registered['returned'],1)
        self.assertEqual(registered['streams'][0]['file_index'],4)
        self.assertNotIn(SECRET,json.dumps(registered))
        self.assertNotIn('/resolve/',json.dumps(registered))
        self.assertEqual(len(list((Path(self.temp.name)/'torrentx-streams').glob('*.json'))),1)

    def test_explicit_sources_can_narrow_but_not_expand_local_configuration(self):
        self.config("torrentio.json", {"manifest_url": f"https://torrentio.strem.fun/providers=nyaasi,tokyotosho|torbox={SECRET}/manifest.json"})
        self.assertEqual(self.listing(providers=["nyaasi"])["state"], "completed")
        url = self.session.get.call_args.args[0]
        self.assertIn("providers=nyaasi/stream/", url)
        self.assertIn("torbox=" + SECRET, url)
        self.session.reset_mock()
        self.assertEqual(self.listing(providers=["yts"])["state"], "failed")
        self.session.get.assert_not_called()

    def test_manifest_override_and_limit(self):
        self.config("torrentio.json", {"manifest_url": "https://torrentio.strem.fun/providers=nyaasi/manifest.json"})
        result = self.listing([raw(), raw(index=9)], limit=1)
        self.assertEqual(result["returned"], 1)
        self.assertTrue(result["limited"])
        self.assertEqual(result["total"], 2)

    def test_no_resolution_side_effect_without_explicit_flag_even_for_cached_marks(self):
        token = self.token()
        self.session.reset_mock()
        result = self.call("resolve_stream", stream_id=token)
        self.assertEqual(result["state"], "needs_provider_resolution")
        self.session.get.assert_not_called()

    def test_resolution_returns_only_the_selected_provider_redirect(self):
        token = self.token()
        response = Response(status=302, location="https://cdn.example.org/chosen.mkv?token=signed")
        self.session.get.return_value = response
        result = self.call("resolve_stream", stream_id=token, allow_provider_download=True)
        self.assertEqual(result["state"], "ready")
        self.assertEqual(result["stream"]["file_index"], 7)
        self.assertEqual(result["url"], response.headers["Location"])
        self.assertTrue(response.closed)
        self.assertFalse(self.session.get.call_args.kwargs["allow_redirects"])

    def test_provider_waiting_and_error_videos_never_become_media(self):
        token = self.token()
        for path, expected in [("downloading_v3.mp4", "waiting_provider"), ("failed_access_v3.mp4", "failed")]:
            self.session.get.return_value = Response(status=302, location=f"https://torrentio.strem.fun/videos/{path}")
            result = self.call("resolve_stream", stream_id=token, allow_provider_download=True)
            self.assertEqual(result["state"], expected)
            self.assertNotIn("url", result)

    def test_error_entries_are_excluded_instead_of_probed(self):
        result = self.listing([{"name": "[RD error]", "url": "https://torrentio.strem.fun/videos/failed_access_v3.mp4"}])
        self.assertEqual(result["skipped"], 1)
        self.assertEqual(result["state"], "failed")
        self.assertFalse(result["streams"])

    def test_validation_before_network_and_path_safe_tokens(self):
        for payload in [dict(media_type="series", id="tt123"), dict(media_type="movie", id="tt123:1:2"),
                        dict(media_type="anime", id="../secret"), dict(media_type="anime", id="kitsu:123", limit=True),
                        dict(media_type="movie", id="tt123", providers=["nyaasi|realdebrid=bad"])]:
            self.assertEqual(self.call(**payload)["state"], "failed")
        for token in ("../secret", "A" * 32, "a" * 32):
            self.assertEqual(self.call("resolve_stream", stream_id=token)["state"], "failed")
        self.session.get.assert_not_called()

    def test_expiry_and_unknown_fields(self):
        token = self.token()
        path = Path(self.temp.name) / "torrentx-streams" / (token + ".json")
        record = json.loads(path.read_text(encoding="utf-8"))
        record["expires_at"] = 1
        write_json(path, record)
        self.assertEqual(self.call("resolve_stream", stream_id=token, allow_provider_download=True)["state"], "failed")
        self.assertEqual(self.call("resolve_stream", stream_id=token, allow_provider_download="false")["state"], "failed")
        self.assertEqual(self.listing(query="guess")["state"], "failed")

    def test_network_errors_and_oversized_responses_are_bounded_and_redacted(self):
        self.session.get.side_effect = RuntimeError("URL contains " + SECRET)
        result = self.call(media_type="movie", id="tt123")
        self.assertEqual(result["state"], "failed")
        self.assertNotIn(SECRET, json.dumps(result))
        self.session.get.side_effect = None
        response = Response(chunks=[b"x" * (8 * 1024 * 1024 + 1)])
        self.session.get.return_value = response
        self.assertEqual(self.call(media_type="movie", id="tt123")["state"], "failed")
        self.assertTrue(response.closed)

    def test_stream_execution_is_independent_and_does_not_persist_signed_url(self):
        token = self.token()
        manager = types.ModuleType("debrid_manager")
        manager.load_config = Mock(return_value={"default_service": "none", "default_downloader": "aria2"})
        manager.send_to_downloader = Mock(return_value={"success": True, "downloader": "aria2"})
        manager.stream_to_player = Mock(return_value={"success": True, "player": "mpv"})
        with patch.dict(sys.modules, {"debrid_manager": manager}), patch.object(torrentio, "request", return_value="https://cdn.example.org/chosen.mkv?secret=signed"):
            result = execution.execute({"schema_version": 1, "operation": "download", "reference": {"kind": "torrentio_stream", "id": token}, "allow_provider_download": True})
            self.assertEqual(result["state"], "submitted")
            manager.send_to_downloader.assert_called_once()
            manager.stream_to_player.assert_not_called()
            record = (Path(self.temp.name) / "torrentx-execution" / (result["job_id"] + ".json")).read_text(encoding="utf-8")
            self.assertNotIn("secret=signed", record)
            result = execution.execute({"schema_version": 1, "operation": "play", "stream_id": token, "allow_provider_download": True})
            self.assertEqual(result["state"], "submitted")
            manager.stream_to_player.assert_called_once()
            manager.send_to_downloader.assert_called_once()


if __name__ == "__main__":
    unittest.main()
