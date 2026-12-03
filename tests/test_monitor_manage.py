import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "skills" / "torrentx"))
import execution
import series_monitor
from runtime_config import write_json


class MonitorManageTests(unittest.TestCase):
    def test_manage_exact_season_and_advance_only_from_confirmed_job(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "tracked_series.json"
            with patch.dict(os.environ, {"TORRENTX_CONFIG_DIR": directory}), patch.object(series_monitor, "CONFIG_PATH", str(path)):
                write_json(path, {"tracked_shows": [], "private_trackers": [{"name": "private", "passkey": "secret"}]})
                base = {"schema_version": 1, "operation": "monitor_manage", "title": "Film", "season": 2}
                def call(action, **fields):
                    return execution.execute({**base, "action": action, **fields})

                self.assertEqual(call("add", current_episode=4)["show"]["next_expected_episode"], 5)
                self.assertEqual(call("add")["state"], "failed")
                self.assertFalse(call("pause")["show"]["active"])
                self.assertTrue(call("resume")["show"]["active"])
                self.assertEqual(call("update", quality="1080p")["show"]["quality"], "1080p")
                self.assertEqual(call("update", current_episode=99)["state"], "failed")

                download, watcher = "a" * 32, "b" * 32
                folder = root / "torrentx-execution"
                write_json(folder / (download + ".json"), {"operation": "download", "result": {"state": "submitted"}})
                watcher_path = folder / (watcher + ".json")
                def save_watch(state, confirmed):
                    write_json(watcher_path, {"operation": "download_watch", "result": {
                        "state": state, "completion_confirmed": confirmed, "download_job_id": download,
                    }})
                save_watch("scheduled", False)
                self.assertEqual(call("record", episode=5, download_job_id=download, watch_job_id=watcher)["state"], "waiting_download")
                self.assertEqual(call("refresh")["show"]["next_expected_episode"], 5)
                save_watch("completed", True)
                reply = call("refresh")
                self.assertEqual(reply["show"]["next_expected_episode"], 6)
                self.assertNotIn("secret", str(reply))
                self.assertIn('"passkey": "secret"', path.read_text())
                remote = "c" * 32
                write_json(folder / (remote + ".json"), {"operation": "download", "result": {
                    "state": "submitted", "remote_host": "media-pc",
                }})
                with patch("execution.status", return_value={"state": "downloading"}):
                    self.assertEqual(call("record", episode=6, download_job_id=remote)["state"], "failed")
                with patch("execution.status", return_value={"state": "completed", "completion_confirmed": True}):
                    self.assertEqual(call("record", episode=6, download_job_id=remote)["next_expected_episode"], 7)
                    self.assertEqual(call("record", episode=7, download_job_id=remote)["state"], "failed")
