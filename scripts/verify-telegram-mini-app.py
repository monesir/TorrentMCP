import argparse
import asyncio
from contextlib import closing
import hashlib
import hmac
import json
from pathlib import Path
import tempfile
import time
import unittest
from urllib.parse import urlencode

from aiohttp import ClientTimeout
from aiohttp.test_utils import TestClient, TestServer

import telegram_mini_app as mini

TOKEN = "1234:test_token"
URI = "magnet:?xt=urn:btih:" + "f" * 40


def signed(user=17, offset=0):
    fields = {"auth_date":str(int(time.time() + offset)),"user":'{"id":' + str(user) + "}"}
    secret = hmac.digest(b"WebAppData", TOKEN.encode(), hashlib.sha256)
    message = "\n".join(f"{k}={v}" for k,v in sorted(fields.items()))
    return urlencode(fields | {"hash":hmac.digest(secret, message.encode(), hashlib.sha256).hex()})


class FixtureTorrentX:
    def __init__(self):
        self.calls = []

    async def call(self, name, args):
        self.calls.append((name, args))
        if name == "search":
            rows = [
                {"title":"Sintel 1080p","claimed":{"resolution":1080},"size_bytes":2 * 10**9,
                 "cache":{"status":"cached"},"reference":{"kind":"magnet","uri":URI}},
                {"title":"Sintel 2160p","claimed":{"resolution":2160},"size_bytes":4 * 10**9,
                 "cache":{"status":"unknown"},"reference":{"kind":"magnet","uri":URI + "&dn=Sintel"}},
            ]
            return {"status":"completed","result":{"results":rows}}
        if name == "download":
            return {"state":"submitted","job_id":"a" * 32,"private_data":"secret must not be returned"}
        if name == "execution_status":
            return {"state":"completed","job_id":"a" * 32}
        raise AssertionError(name)


class MiniAppTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.state = Path(directory.name) / "state.sqlite"
        self.trx = FixtureTorrentX()
        app = mini.make_app(mini.MiniApp(TOKEN, 17, mini.Choices(self.state), self.trx))
        self.client = TestClient(TestServer(app))
        await self.client.start_server()
        self.addAsyncCleanup(self.client.close)
        self.auth = {"X-Telegram-Init-Data":signed()}

    async def search(self):
        response = await self.client.post("/api/search", headers=self.auth,
                                          json={"query":"Sintel","category":"movies"})
        self.assertEqual(response.status, 200)
        return (await response.json())["releases"]

    async def test_same_bot_authentication_and_expiry(self):
        for raw in (signed(18), signed(offset=-5000), signed() + "&user=%7B%22id%22%3A19%7D", "unsigned"):
            response = await self.client.post("/api/search", headers={"X-Telegram-Init-Data":raw},
                                              json={"query":"Sintel"})
            self.assertEqual(response.status, 401)
        self.assertEqual(self.trx.calls, [])

    async def test_mini_app_assets(self):
        for path in ("/", "/app.js", "/style.css"):
            response = await self.client.get(path)
            self.assertEqual(response.status, 200)
            self.assertEqual(response.headers["Cache-Control"], "no-store")
            self.assertTrue(await response.read())
        self.assertEqual((await self.client.get("/private.txt")).status, 404)

    async def test_search_cache_pick_and_download_only_the_exact_selection(self):
        rows = await self.search()
        self.assertEqual([row["cache"] for row in rows], ["cached","unknown"])
        self.assertNotIn(URI, str(rows))
        self.assertEqual(self.trx.calls[0][1]["cache"], {"service":"torbox","mode":"prefer"})
        choice = rows[1]["id"]
        forbidden = await self.client.post("/api/download", headers=self.auth, json={"id":choice})
        self.assertEqual(forbidden.status, 409)
        self.assertEqual(len(self.trx.calls), 1)
        for _ in range(2):
            response = await self.client.post("/api/download", headers=self.auth,
                                              json={"id":choice, "allow_provider_download":True,
                                                    "reference":{"kind":"magnet","uri":"must-not-be-used"}})
            self.assertEqual(response.status, 200)
            self.assertEqual(await response.json(), {"state":"submitted","job_id":"a"*32})
        self.assertEqual(len(self.trx.calls), 2)
        name, args = self.trx.calls[1]
        self.assertEqual(name, "download")
        self.assertEqual(args["reference"]["uri"], URI + "&dn=Sintel")
        self.assertTrue(args["allow_provider_download"])
        self.assertEqual(args["download"], {"service":"torbox"})
        response = await self.client.get(f"/api/download/{choice}", headers=self.auth)
        self.assertEqual((await response.json())["state"], "completed")

    async def test_device_download_uses_configured_client_and_directory(self):
        choice = (await self.search())[0]["id"]
        app = mini.MiniApp(TOKEN, 17, mini.Choices(self.state), self.trx,
                           self.state.parent, download_client="aria2")
        receipt = await app.submit_choice(17, {"id":choice})
        self.assertEqual(receipt["state"], "submitted")
        self.assertEqual(self.trx.calls[-1][1]["download"],
                         {"service":"torbox","client":"aria2","output_dir":str(self.state.parent)})

    async def test_cached_download_does_not_allow_a_provider_cache_miss(self):
        choice = (await self.search())[0]["id"]
        response = await self.client.post("/api/download", headers=self.auth, json={"id":choice})
        self.assertEqual(response.status, 200)
        self.assertFalse(self.trx.calls[-1][1]["allow_provider_download"])

    async def test_download_history_survives_expired_search_and_can_be_checked_without_resubmission(self):
        row = (await self.search())[0]
        response = await self.client.get("/api/downloads", headers=self.auth)
        self.assertEqual(await response.json(), {"downloads":[]})
        await self.client.post("/api/download", headers=self.auth, json={"id":row["id"]})
        reopened = mini.Choices(self.state)
        with closing(reopened.open()) as db, db:
            db.execute("UPDATE choices SET expires=0")
        await self.search()
        response = await self.client.get("/api/downloads", headers=self.auth)
        history = (await response.json())["downloads"]
        self.assertEqual(len(history), 1)
        self.assertEqual(history[0]["title"], row["title"])
        self.assertNotIn("job_id", history[0])
        self.assertNotIn("reference", history[0])
        self.assertEqual(reopened.recent(123), [])
        response = await self.client.post("/api/download", headers=self.auth, json={"id":row["id"]})
        self.assertEqual(response.status, 404)
        response = await self.client.get(f'/api/download/{row["id"]}', headers=self.auth)
        self.assertEqual((await response.json())["state"], "completed")
        with closing(reopened.open()) as db, db:
            db.execute("UPDATE choice_details SET submitted_at=0 WHERE id=?", (row["id"],))
        self.assertEqual(reopened.recent(17), [])
        self.assertEqual([name for name, _ in self.trx.calls].count("download"), 1)

    async def test_history_does_not_extend_automatic_provider_preparation(self):
        choice = (await self.search())[0]["id"]
        choices = mini.Choices(self.state)
        choices.claim(choice, 17, False)
        choices.receipt(choice, {"state":"waiting_provider","job_id":"c"*32})
        self.assertEqual(len(choices.pending(17)), 1)
        with closing(choices.open()) as db, db:
            db.execute("UPDATE choices SET expires=0 WHERE id=?", (choice,))
        self.assertEqual(choices.pending(17), [])
        status = await self.client.get(f"/api/download/{choice}", headers=self.auth)
        self.assertEqual((await status.json())["state"], "provider_wait_expired")
        self.assertEqual(choices.recent(17)[0]["state"], "provider_wait_expired")
        self.assertEqual([name for name, _ in self.trx.calls], ["search"])

    async def test_native_progress_shows_completion_only_with_evidence(self):
        choice = (await self.search())[0]["id"]
        await self.client.post("/api/download", headers=self.auth, json={"id":choice})
        job_id = "a" * 32
        for phase, confirmed, expected, done in [
            ("downloading", False, "downloading", 0),
            ("completed", False, "submitted", 1),
            ("completed", True, "completed", 1),
        ]:
            self.trx.call = lambda *_: asyncio.sleep(0, result={
                "job_id":job_id, "state":"submitted", "completion_confirmed":confirmed,
                "download_progress":{"state":phase,"files_total":1,"files_completed":done,
                                     "target_path":"private path"},
            })
            response = await self.client.get(f"/api/download/{choice}", headers=self.auth)
            self.assertEqual(await response.json(), {"state":expected,"job_id":job_id,
                                                     "files_total":1,"files_completed":done})

    async def test_claim_survives_restart_and_unknown_submission_is_not_repeated(self):
        choice = (await self.search())[0]["id"]
        original = mini.Choices(self.state)
        ref, receipt = original.claim(choice, 17, False)
        self.assertEqual(ref["uri"], URI)
        self.assertIsNone(receipt)
        another = mini.Choices(self.state)
        self.assertEqual(another.claim(choice, 17, True), (None, {"state":"submission_unknown"}))


    async def test_waiting_cloud_job_resumes_exact_transfer_once(self):
        choice = (await self.search())[0]["id"]
        self.calls = []
        async def provider(name, args):
            self.calls.append((name, args))
            if name == "execution_status":
                return {"state":"provider_ready","service":"torbox","transfer_id":"315"}
            return {"state":"submitted","job_id":"d" * 32}
        self.trx.call = provider
        choices = mini.Choices(self.state)
        choices.receipt(choice, {"state":"waiting_provider","job_id":"b" * 32})
        app = mini.MiniApp(TOKEN, 17, choices, self.trx, download_client="aria2")
        await app.resume_ready()
        await app.resume_ready()
        self.assertEqual(len(self.calls), 2)
        self.assertEqual(self.calls[1][1]["reference"],
                         {"kind":"provider_transfer","id":"315","service":"torbox"})
        self.assertEqual(self.calls[1][1]["download"], {"service":"torbox","client":"aria2"})
        self.assertEqual(choices.status(choice, 17), {"state":"submitted","job_id":"d" * 32})


async def real_search(exe, query):
    with tempfile.TemporaryDirectory() as directory:
        choices = mini.Choices(Path(directory) / "live.sqlite")
        app = mini.make_app(mini.MiniApp(TOKEN, 17, choices, mini.TorrentX(exe)))
        async with TestClient(TestServer(app), timeout=ClientTimeout(total=100)) as client:
            response = await client.post("/api/search", json={"query":query, "category":"movies"},
                                         headers={"X-Telegram-Init-Data":signed()})
            if response.status != 200:
                raise RuntimeError(f"Search returned HTTP {response.status}")
            report = await response.json()
            rows = report["releases"]
            print(json.dumps({"releases":len(rows), "partial":report["partial"], "failed":report["failed"],
                              "cache":{state:sum(row["cache"] == state for row in rows) for state in sorted(mini.CACHE)}}))
            if not rows or any("reference" in row for row in rows):
                raise RuntimeError("No release or private reference was exposed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--trx", type=Path)
    parser.add_argument("--query", default="Sintel")
    args = parser.parse_args()
    if args.trx:
        asyncio.run(real_search(args.trx.resolve(), args.query))
    else:
        unittest.main(argv=[__file__])
