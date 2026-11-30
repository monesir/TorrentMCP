import base64
import gzip
from itertools import islice
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from threading import Event
import time
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "skills" / "torrentx"))
import execution
import remote_download


class RemoteDownloadTests(unittest.TestCase):
    def test_requested_provider_wait_polls_early_then_returns_to_normal_cadence(self):
        for budget, expected in [(0,[20,20,20,20,20]),(5000,[3,17,20,20,20]),
                                 (20000,[3,6,11,20,20])]:
            self.assertEqual(list(islice(remote_download.provider_poll_intervals(budget),5)), expected)

    def test_status_wait_is_one_bounded_ssh_rpc(self):
        reply = subprocess.CompletedProcess([], 0, '{"state":"completed","completion_confirmed":true}', "")
        with patch.object(subprocess, "run", return_value=reply) as run:
            result = remote_download.call("my-host", "status", "a" * 32, {"wait_ms": 19_999})
        self.assertTrue(result["completion_confirmed"])
        self.assertEqual(run.call_count, 1)
        self.assertAlmostEqual(run.call_args.kwargs["timeout"], 44.999)
        count, *chunks = run.call_args.kwargs["input"].splitlines()
        self.assertEqual(int(count), len(chunks))
        payload = json.loads(gzip.decompress(base64.b64decode("".join(chunks))))
        self.assertEqual(payload["request"], {"wait_ms": 19_999})
        with self.assertRaises(ValueError):
            remote_download.call("my-host", "status", "a" * 32, {"wait_ms": 20_001})

    def test_execution_forwards_valid_wait_and_rejects_invalid_wait(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {"TORRENTX_CONFIG_DIR": directory}):
            job = "a" * 32
            record = Path(directory) / "torrentx-execution" / (job + ".json")
            record.parent.mkdir()
            record.write_text(json.dumps({"result":{"state":"submitted","remote_host":"my-host"}}))
            args = {"schema_version":1, "operation":"status", "job_id":job, "wait_ms":10}
            with patch.object(remote_download, "call", return_value={"state":"completed"}) as rpc:
                self.assertEqual(execution.execute(args)["state"], "completed")
                rpc.assert_called_once_with("my-host", "status", job, {"wait_ms":10})
                self.assertEqual(execution.execute({**args, "wait_ms":True})["state"], "failed")

    def test_waiting_torbox_resumes_same_job_and_transfer_without_magnet(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {"TORRENTX_CONFIG_DIR": directory}):
            record = Path(directory) / "torrentx-execution" / ("b" * 32 + ".json")
            local = Path(directory) / "chosen.srt"
            local.write_bytes(b"original subtitle")
            attachment = remote_download.prepare_subtitle(local)
            options = {"remote_host": "my-host", "output_dir": r"E:\Movies", "remote_subtitle_path": str(local)}
            with patch("download_watch.detached", return_value=123):
                pending = remote_download.schedule_wait(
                    {"reference": {"kind": "magnet", "uri": "magnet:?private"}, "download": options,
                     "selection": {"paths":["Season/main.mkv"]}},
                    {"service": "torbox", "state": "waiting_provider", "transfer_id": "42"}, "b" * 32, record,
                    subtitle=attachment,
                )
            local.write_bytes(b"changed subtitle")
            manifest = record.with_suffix(".remote-wait")
            self.assertNotIn("magnet:", manifest.read_text())
            self.assertTrue(pending["remote_auto_wait"])
            self.assertGreater(pending["deadline_at"], time.time())
            with patch("download_execution.read_transfer", side_effect=[
                {"state": "waiting_provider"},
                {"state":"provider_ready","service":"torbox","transfer_id":"42","files":[]}
            ]), patch.object(remote_download.time, "sleep"), patch(
                "download_execution.submit", return_value={"state": "submitted"}
            ) as deliver:
                remote_download.wait_for_provider(manifest)
            self.assertEqual(deliver.call_args.args[0]["reference"],
                             {"kind": "provider_transfer", "service": "torbox", "id": "42"})
            self.assertEqual(deliver.call_args.args[2], "b" * 32)
            self.assertEqual(deliver.call_args.kwargs["ready_transfer"]["transfer_id"], "42")
            self.assertEqual(deliver.call_args.kwargs["subtitle"], attachment)
            self.assertNotIn("remote_subtitle_path", deliver.call_args.args[0]["download"])
            final = json.loads(record.read_text())["result"]
            self.assertEqual(final["state"], "submitted")
            self.assertFalse(final["remote_auto_wait"])
            self.assertEqual(json.loads(record.read_text())["remote_selected_path"], "Season/main.mkv")
            self.assertFalse(manifest.exists())

    def test_ready_handoff_uses_exact_manifest_without_refetching_or_adding(self):
        from download_execution import ExecutionError, submit
        selected = {"id":"7","path":"pack/main.mkv","size_bytes":123}
        manifest = {"state":"provider_ready","service":"torbox","transfer_id":"42",
                    "files":[{"id":"8","path":"pack/bonus.mkv","size_bytes":700},selected]}
        request = {"reference":{"kind":"provider_transfer","service":"torbox","id":"42"},
                   "selection":{"paths":["pack/main.mkv"]},
                   "download":{"remote_host":"my-host","output_dir":r"E:\Movies"}}
        adapter = Mock()
        adapter.links.return_value = [{"url":"https://example.test/selected", "name":"main.mkv"}]
        with patch("download_execution.provider", return_value=adapter), \
             patch.object(remote_download, "preflight", return_value={"state":"remote_ready"}) as preflight, \
             patch.object(remote_download, "submit", return_value={"state":"submitted"}) as remote:
            result = submit(request, None, "a"*32, ready_transfer=manifest)
            self.assertEqual(result["state"], "submitted")
            preflight.assert_called_once()
            adapter.status.assert_not_called()
            adapter.add.assert_not_called()
            adapter.links.assert_called_once_with("42", [selected])
            self.assertEqual(remote.call_args.args[0][0]["size_bytes"], 123)
            with self.assertRaises(ExecutionError):
                submit(request, None, "a"*32, ready_transfer={**manifest,"transfer_id":"43"})
            self.assertEqual(remote.call_count, 1)

    def test_owned_torbox_lookup_overlaps_preflight_without_issuing_links_early(self):
        from download_execution import submit
        selected = {"id":"7","path":"pack/main.mkv","size_bytes":123}
        request = {"reference":{"kind":"provider_transfer","service":"torbox","id":"42"},
                   "selection":{"paths":["pack/main.mkv"]},
                   "download":{"remote_host":"my-host","output_dir":r"E:\Movies"}}
        for ready in (False, True):
            adapter = Mock()
            lookup_started, checked = Event(), Event()
            def lookup(identifier):
                self.assertEqual(identifier, "42")
                lookup_started.set()
                self.assertTrue(checked.wait(2))
                return {"state":"provider_ready","service":"torbox","transfer_id":"42","files":[selected]}
            def preflight(*_):
                self.assertTrue(lookup_started.wait(2))
                adapter.links.assert_not_called()
                checked.set()
                return {"state":"remote_ready"} if ready else {"state":"failed","error":{"code":"remote_destination_unavailable"}}
            adapter.status.side_effect = lookup
            adapter.links.return_value = [{"url":"https://example.test/selected","name":"main.mkv"}]
            with patch("download_execution.provider", return_value=adapter), \
                 patch.object(remote_download, "preflight", side_effect=preflight), \
                 patch.object(remote_download, "submit", return_value={"state":"submitted"}) as remote:
                result = submit(request, None, "a"*32)
            self.assertEqual(result["state"], "submitted" if ready else "failed")
            self.assertEqual(adapter.links.call_count, int(ready))
            self.assertEqual(remote.call_count, int(ready))
            adapter.add.assert_not_called()

    def test_selected_manifest_paths_preserve_order_and_reject_ambiguous_matches(self):
        from download_execution import ExecutionError, selected_files
        first = {"id":1, "path":"/Season/First.mkv"}
        second = {"id":2, "path":"Season/Second.mkv"}
        manifest = [first, second, {"id":3,"path":"Season/bonus.srt"}]
        selected = {"paths":["/Season/Second.mkv","Season/First.mkv"]}
        self.assertEqual(selected_files(manifest, selected), [second, first])
        for files, paths in [
            (manifest, ["Season/bonus.srt"]),
            (manifest, ["Season/first.mkv"]),
            (manifest + [{"id":4,"path":"Season/First.mkv"}], selected["paths"]),
        ]:
            with self.assertRaises(ExecutionError):
                selected_files(files, {"paths":paths})

    def test_ssh_destination_is_user_supplied_and_cannot_supply_options(self):
        for host in ("my-pc", "windows.example.test", "user@192.0.2.4", "user@2001:db8::4"):
            remote_download.validate(host, r"D:\Movies")
        for host in ("-oProxyCommand=bad", "a b", "@pc", "u@a@pc", "pc;bad"):
            with self.assertRaises(ValueError):
                remote_download.validate(host, r"D:\Movies")
        with self.assertRaises(ValueError):
            remote_download.validate("my-pc", r"\Movies")

    def test_signed_url_only_travels_in_ssh_stdin(self):
        signed = "https://example.test/video?signature=private-value"
        with patch.object(subprocess, "run", return_value=subprocess.CompletedProcess(
            [], 0, '{"state":"submitted"}', "",
        )) as run:
            reply = remote_download.submit(
                [{"url": signed, "name": "Movie.mkv", "size_bytes": 123}],
                {"remote_host": "user@my-pc", "output_dir": r"E:\Movies"}, "a" * 32,
            )
        argv = run.call_args.args[0]
        count, *chunks = run.call_args.kwargs["input"].splitlines()
        self.assertEqual(int(count), len(chunks))
        payload = json.loads(gzip.decompress(base64.b64decode("".join(chunks))))
        self.assertIn("user@my-pc", argv)
        self.assertNotIn(signed, " ".join(argv))
        self.assertEqual(payload["request"]["files"], [{"url": signed, "name": "Movie.mkv", "size_bytes": 123}])
        self.assertNotIn(signed, json.dumps(reply))

    def test_direct_https_uses_one_remote_submission_without_provider_calls(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {"TORRENTX_CONFIG_DIR": directory}), \
             patch("download_execution.provider") as provider, \
             patch.object(remote_download, "call", return_value={"state":"failed","error":{"code":"remote_target_exists"}}) as rpc:
            result = execution.execute({
                "schema_version":1, "operation":"download",
                "reference":{"kind":"https","uri":"https://example.test/video.mkv"},
                "download":{"remote_host":"my-host","output_dir":r"E:\Movies"},
            })
        provider.assert_not_called()
        self.assertEqual(rpc.call_count, 1)
        self.assertEqual(rpc.call_args.args[1], "submit")
        self.assertEqual(result["error"]["code"], "remote_target_exists")

    def test_submit_can_wait_for_receipt_and_resume_downloading_state(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {"TORRENTX_CONFIG_DIR": directory}), \
             patch.object(remote_download, "call", side_effect=[
                 {"state":"downloading","bytes_downloaded":99},
                 {"state":"completed","completion_confirmed":True},
             ]) as rpc:
            request = {
                "schema_version":1,"operation":"download",
                "reference":{"kind":"https","uri":"https://example.test/video.mkv"},
                "download":{"remote_host":"my-host","output_dir":r"E:\Movies","remote_wait_ms":2500},
            }
            pending = execution.execute(request)
            self.assertEqual(pending["state"], "downloading")
            self.assertEqual(rpc.call_args.args[3]["wait_ms"], 2500)
            completed = execution.execute({"schema_version":1,"operation":"status","job_id":pending["job_id"]})
            self.assertTrue(completed["completion_confirmed"])
            self.assertEqual(rpc.call_args.args[2], pending["job_id"])
            invalid = dict(request, download={"output_dir":r"E:\Movies","remote_wait_ms":1})
            self.assertEqual(execution.execute(invalid)["state"], "failed")
            self.assertEqual([call.args[1] for call in rpc.call_args_list], ["submit", "status"])

    def test_magnet_defaults_to_local_torbox_and_refreshes_remote_status(self):
        film = {"id": "5", "path": "Film.mkv", "size_bytes": 20}
        provider = Mock()
        provider.add.return_value = "42"
        provider.status.return_value = {
            "service": "torbox", "state": "provider_ready", "transfer_id": "42", "files": [film],
        }
        provider.links.return_value = [{"url": "https://example.test/signed", "name": "Film.mkv"}]
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {"TORRENTX_CONFIG_DIR": directory}), \
             patch("download_execution.provider", return_value=provider) as adapter, \
             patch.object(remote_download, "call", side_effect=[
                 {"state": "remote_ready"}, {"state": "submitted", "completion_confirmed": False},
                 {"state": "completed", "completion_confirmed": True},
             ]) as ssh:
            submitted = execution.execute({
                "schema_version": 1, "operation": "download",
                "reference": {"kind": "magnet", "uri": "magnet:?xt=urn:btih:" + "a" * 40},
                "download": {"remote_host": "my-host", "output_dir": r"E:\Movies"},
            })
            self.assertEqual(submitted["state"], "submitted")
            completed = execution.execute({
                "schema_version": 1, "operation": "status", "job_id": submitted["job_id"],
            })
            repeated = execution.execute({
                "schema_version": 1, "operation": "status", "job_id": submitted["job_id"],
            })
            self.assertEqual(repeated, completed)
        self.assertEqual(adapter.call_args.args[0], "torbox")
        self.assertEqual([call.args[1] for call in ssh.call_args_list], ["preflight", "submit", "status"])
        self.assertEqual(ssh.call_args_list[1].args[3]["files"][0]["size_bytes"], 20)
        self.assertTrue(completed["completion_confirmed"])

    def test_unreachable_remote_status_retains_resumable_receipt(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {"TORRENTX_CONFIG_DIR": directory}):
            job_id = "b" * 32
            path = Path(directory) / "torrentx-execution" / (job_id + ".json")
            submitted = {"operation":"download", "result":{"state":"submitted", "remote_host":"my-host"}}
            execution.write_json(path, submitted)
            request = {"schema_version":1,"operation":"status","job_id":job_id}
            with patch.object(remote_download, "call", side_effect=[
                {"state":"remote_unreachable", "completion_confirmed":False},
                {"state":"completed", "completion_confirmed":True},
            ]) as ssh:
                self.assertEqual(execution.execute(request)["state"], "remote_unreachable")
                self.assertEqual(execution.read_json(path), submitted)
                self.assertTrue(execution.execute(request)["completion_confirmed"])
                self.assertTrue(execution.execute(request)["completion_confirmed"])
                self.assertEqual(ssh.call_count, 2)

    def test_remote_sha256_validation_precedes_any_connection(self):
        url = {"kind":"https","uri":"https://example.test/video.mkv"}
        provider = {"kind":"provider_transfer","service":"torbox","id":"5"}
        remote = {"remote_host":"my-host","output_dir":r"E:\Movies"}
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {"TORRENTX_CONFIG_DIR":directory}), \
             patch.object(remote_download, "call", return_value={"state":"submitted"}) as ssh:
            request = {"schema_version":1,"operation":"download","reference":url,
                       "download":{**remote,"remote_expected_sha256":"A"*64}}
            self.assertEqual(execution.execute(request)["state"], "submitted")
            self.assertEqual(ssh.call_args.args[3]["expected_sha256"], "a"*64)
            ssh.reset_mock()
            invalid = [
                {**request,"download":{**remote,"remote_expected_sha256":"invalid"}},
                {**request,"download":{"remote_expected_sha256":"a"*64}},
                {**request,"reference":provider},
                {**request,"reference":provider,"selection":{"paths":["a.mkv","b.mkv"]}},
            ]
            for case in invalid:
                self.assertEqual(execution.execute(case)["state"], "failed")
            ssh.assert_not_called()

    def test_remote_subtitle_sends_only_selected_bytes_and_rejects_invalid_sources(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {"TORRENTX_CONFIG_DIR":directory}), \
             patch.object(remote_download, "call", return_value={"state":"submitted"}) as ssh:
            local = Path(directory) / "prepared.srt"
            data = "1\r\n00:00:00,000 --> 00:00:01,000\r\nأهلًا\r\n".encode("utf-8-sig")
            local.write_bytes(data)
            options = {"remote_host":"my-host","output_dir":r"E:\Movies","remote_subtitle_path":str(local)}
            request = {"schema_version":1,"operation":"download","reference":{
                       "kind":"https","uri":"https://example.test/video.mkv"},"download":options}
            self.assertEqual(execution.execute(request)["state"], "submitted")
            prepared = ssh.call_args.args[3]["subtitle"]
            self.assertEqual(base64.b64decode(prepared["data"]), data)
            self.assertEqual(prepared["extension"], ".srt")
            self.assertNotIn(str(local), json.dumps(ssh.call_args.args[3]))
            ssh.reset_mock()
            for invalid in ["relative.srt", str(local.with_suffix(".exe")), str(local.with_name("missing.srt"))]:
                self.assertEqual(execution.execute({**request,"download":{**options,"remote_subtitle_path":invalid}})["state"],"failed")
            local.write_bytes(b"x" * (remote_download.MAX_SUBTITLE_BYTES + 1))
            self.assertEqual(execution.execute(request)["state"],"failed")
            ssh.assert_not_called()

    def test_remote_download_reply_retains_exact_selection_and_full_saved_manifest(self):
        files = [{"id":str(i),"path":f"Season/E{i:04}.mkv","size_bytes":2150,"selected":True}
                 for i in range(1200)]
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {"TORRENTX_CONFIG_DIR":directory}), \
             patch("download_execution.submit",return_value={"state":"completed","completion_confirmed":True,
                    "remote_host":"pc","service":"torbox","transfer_id":"42","files":files}) as submit:
            request = {"schema_version":1,"operation":"download",
                       "reference":{"kind":"provider_transfer","service":"torbox","id":"42"},
                       "selection":{"paths":["/Season/E0600.mkv"]},
                       "download":{"remote_host":"pc","output_dir":r"E:\Movies"}}
            result = execution.execute(request)
            status_request = {"schema_version":1,"operation":"status","job_id":result["job_id"]}
            status = execution.execute({**status_request,"view":"full"})
            compact = execution.execute(status_request)
            self.assertEqual(status["files"], files)
            self.assertEqual(result["files"], [files[600]])
            self.assertEqual(compact["files"], result["files"])
            self.assertEqual(result["manifest_file_count"], 1200)
            self.assertEqual(result["file_scope"], "selected")
            self.assertTrue(result["completion_confirmed"])
            self.assertEqual(result["transfer_id"], "42")
            self.assertEqual(result["job_id"], status["job_id"])
            submit.assert_called_once()
            before, after = [len(json.dumps(x, separators=(",",":")).encode()) for x in (status,result)]
            self.assertLess(after, before // 10)
            print(f"remote_provider_receipt_before_bytes={before} after={after}")
        for ambiguous in ([files[600],files[600].copy()], [files[0],files[1]]):
            unresolved = {"state":"downloading","remote_host":"pc","files":ambiguous}
            self.assertEqual(execution.remote_download_reply("/Season/E0600.mkv", unresolved), unresolved)

    def test_live_status_persists_complete_receipt_before_projecting(self):
        first = {"id":"1","path":"Season/first.mkv"}
        second = {"id":"2","path":"Season/second.mkv"}
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {"TORRENTX_CONFIG_DIR":directory}):
            job_id = "c"*32
            path = Path(directory) / "torrentx-execution" / (job_id + ".json")
            execution.write_json(path, {"operation":"download","remote_selected_path":second["path"],
                "result":{"state":"submitted","remote_host":"pc","files":[first,second]}})
            request = {"schema_version":1,"operation":"status","job_id":job_id}
            with patch.object(remote_download, "call", return_value={"state":"completed","completion_confirmed":True}) as ssh:
                self.assertEqual(execution.execute(request)["files"], [second])
                self.assertEqual(execution.execute({**request,"view":"full"})["files"], [first,second])
                ssh.assert_called_once()


if __name__ == "__main__":
    unittest.main()
