"""Verify shared Telegram search and download routing on one TLS origin."""
import argparse
from contextlib import closing
import asyncio
import hashlib
import hmac
import importlib.util
import json
from pathlib import Path
import ssl
import tempfile
import time
from urllib.parse import urlencode

from aiohttp import ClientSession, TCPConnector
from aiohttp.test_utils import TestServer

import telegram_mini_app as mini

TOKEN = "1234:shared_test_token"


def load(name, filename):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(filename))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gateway_module = load("gateway", "telegram-mini-app-shared.py")
device_module = load("device", "telegram-mini-app-device.py")


def auth(user):
    data = {"auth_date":str(int(time.time())), "user":json.dumps({"id":user})}
    secret = hmac.digest(b"WebAppData", TOKEN.encode(), hashlib.sha256)
    fields = "\n".join(f"{key}={value}" for key,value in sorted(data.items())).encode()
    data["hash"] = hmac.digest(secret, fields, hashlib.sha256).hex()
    return {"X-Telegram-Init-Data":urlencode(data)}


class Fixture:
    def __init__(self, identity):
        self.calls = []
        self.fail_search = False
        self.reference = "magnet:?xt=urn:btih:" + identity * 40

    async def call(self, name, args):
        self.calls.append((name,args))
        if name == "search":
            if self.fail_search:
                raise mini.ToolError("fixture unavailable")
            assert args["cache"] == {"service":"torbox","mode":"prefer"}
            return {"status":"completed","result":{"results":[
                {"title":"Controlled release","reference":{"kind":"magnet","uri":self.reference},
                 "cache":{"status":"cached"},"size_bytes":1024,"claimed":{"resolution":1080}},
            ]}}
        if name == "download":
            assert args["reference"]["uri"] == self.reference
            return {"state":"submitted","job_id":"1" * 32}
        if name == "execution_status":
            return {"state":"completed","job_id":"1" * 32}
        raise AssertionError(name)


class FixtureDownload(Fixture):
    url = "https://interactive-examples.mdn.mozilla.net/media/cc0-videos/flower.mp4"

    def __init__(self, executable, directory):
        super().__init__("a")
        self.trx = mini.TorrentX(executable)
        self.file = directory / "shared-fixture.mp4"

    async def call(self, name, args):
        if name != "download":
            return await super().call(name, args)
        self.calls.append((name, args))
        assert args["reference"]["uri"] == self.reference
        return await self.trx.call("download", {
            "reference":{"kind":"https","uri":self.url},
            "filename":self.file.name,
            "download":{"service":"none","client":"aria2","output_dir":str(self.file.parent)},
        })

    async def check_bytes(self):
        expected_size = 1_128_375
        expected_hash = "0cd83d944a6ca7822b4a8306cecc60a36e859b041f6702c6a1ad9ead78924451"
        for _ in range(35):
            if self.file.exists() and self.file.stat().st_size == expected_size:
                if hashlib.sha256(self.file.read_bytes()).hexdigest() == expected_hash:
                    return self.file.stat().st_size
            await asyncio.sleep(1)
        raise AssertionError("Controlled native download did not match the source bytes")


async def verify(args, folder):
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(args.cert, args.key)
    trust = ssl.create_default_context(cafile=args.cert)
    gateway = gateway_module.Gateway(TOKEN, folder / "central.sqlite", "torrentx_test_bot")
    server = TestServer(gateway_module.make_app(gateway), scheme="https")
    await server.start_server(ssl=tls)
    try:
        async with ClientSession(connector=TCPConnector(ssl=trust)) as http:
            origin = str(server.make_url("/")).rstrip("/")
            async def request(method, path, headers=None, data=None, expected=200):
                async with http.request(method, origin + path, headers=headers, json=data) as response:
                    assert response.status == expected, (method, path, response.status, await response.text())
                    if expected < 300:
                        return await response.json()
                    return None
            async def pair(user, name):
                code = (await request("POST", "/api/pair-code", auth(user), {}))["code"]
                data = {"code":code, "name":name}
                identity = await request("POST", "/device/pair", data=data, expected=201)
                await request("POST", "/device/pair", data=data, expected=403)
                return identity
            first, second = await pair(18, "PC one"), await pair(29, "PC two")
            bridge = {"Authorization":"Bearer " + hashlib.sha256(
                ("torrentx-telegram-link-v1:" + TOKEN).encode("ascii")).hexdigest()}
            secret = "A" * 43
            started = await request("POST", "/device/link/start", data={"name":"New PC","token":secret}, expected=201)
            ticket = started["id"]
            assert started["url"] == "https://t.me/torrentx_test_bot?start=link_" + ticket
            poll = {"id":ticket, "token":secret}
            approve = {"id":ticket, "owner":37}
            await request("POST", "/device/link/finish", data=poll, expected=202)
            await request("POST", "/bot/link/approve", data=approve, expected=401)
            await request("POST", "/bot/link/approve", bridge, approve, expected=404)
            preview = await request("POST", "/bot/link/preview", bridge, approve)
            assert preview == {"name":"New PC","approved":False}
            await request("POST", "/bot/link/approve", bridge, {**approve,"owner":29}, expected=404)
            await request("POST", "/device/link/finish", data={**poll,"token":"B"*43}, expected=404)
            await request("POST", "/device/link/finish", data=poll, expected=202)
            assert await request("POST", "/bot/link/approve", bridge, approve) == {"approved":True}
            linked = await request("POST", "/device/link/finish", data=poll)
            assert linked == await request("POST", "/device/link/finish", data=poll)
            new_pc = linked["device_id"]
            await request("POST", "/device/heartbeat", {"Authorization":"Bearer " + secret})
            assert [d["id"] for d in (await request("GET", "/api/devices", auth(37)))["devices"]] == [new_pc]
            await request("DELETE", "/api/devices/" + new_pc, auth(37))
            await request("POST", "/device/link/finish", data=poll, expected=404)
            expired = await request("POST", "/device/link/start", data={"name":"Expired","token":"C"*43}, expected=201)
            with closing(gateway.open()) as db, db:
                db.execute("UPDATE device_links SET expires=0 WHERE id=?", (expired["id"],))
            await request("POST", "/bot/link/preview", bridge, {**approve,"id":expired["id"]}, expected=404)

            pc, other = first["device_id"], second["device_id"]
            assert [device["id"] for device in (await request("GET","/api/devices",auth(18)))["devices"]] == [pc]
            assert [device["id"] for device in (await request("GET","/api/devices",auth(29)))["devices"]] == [other]
            await request("GET", "/api/devices", expected=401)
            await request("POST", "/api/download", auth(29), {"device":pc,"id":"a"*32}, expected=404)
            first_trx = mini.TorrentX(args.trx.resolve()) if args.trx else Fixture("a")
            if args.download_fixture:
                first_trx = FixtureDownload(args.download_fixture.resolve(), folder)
            second_trx = Fixture("b")
            first_app = mini.MiniApp("", 1, mini.Choices(folder/"pc-one.sqlite"), first_trx)
            second_app = mini.MiniApp("", 1, mini.Choices(folder/"pc-two.sqlite"), second_trx)
            first_worker = device_module.Worker(http, origin, first["device_token"], first_app)
            second_worker = device_module.Worker(http, origin, second["device_token"], second_app)
            assert await first_worker.post("/device/heartbeat")
            assert await second_worker.post("/device/heartbeat")
            second_trx.fail_search = True
            error_job = await request("POST","/api/search",auth(29),{"device":other,"query":"Sintel"}, expected=202)
            assert await second_worker.once()
            error = await request("GET","/api/jobs/"+error_job["pending"],auth(29))
            assert error == {"error":"torrentx_unavailable"}
            assert await second_worker.post("/device/heartbeat")
            second_trx.calls.clear()
            search_payload = {"device":pc,"query":"Sintel"}
            queued = await request("POST","/api/search",auth(18),search_payload, expected=202)
            assert queued == await request("POST","/api/search",auth(18),search_payload, expected=202)
            job_url = "/api/jobs/" + queued["pending"]
            await request("GET",job_url,auth(29),expected=404)
            await request("POST","/device/result/"+queued["pending"],second_worker.header,{"value":{}},expected=404)
            assert not await second_worker.once()
            assert await first_worker.once()
            results = await request("GET",job_url,auth(18))
            assert isinstance(results.get("releases"), list) and results["releases"], results
            assert "magnet:" not in json.dumps(results)
            if args.trx:
                print(json.dumps({"live_search":len(results["releases"]),
                                  "cached":sum(r["cache"]=="cached" for r in results["releases"])}))
                return
            assert results["releases"][0]["cache"] == "cached"
            choice = results["releases"][0]["id"]
            command = {"device":pc,"id":choice}
            download = await request("POST","/api/download",auth(18),command,expected=202)
            assert download == await request("POST","/api/download",auth(18),command,expected=202)
            assert not await second_worker.once()
            result_url = "/device/result/" + download["pending"]
            normal_post = first_worker.post

            async def drop_upload(path, data=None, **options):
                if path == result_url:
                    return None
                return await normal_post(path, data, **options)

            first_worker.post = drop_upload
            assert await first_worker.once()
            assert first_worker.outbox.next()[0] == download["pending"]
            await request("GET","/api/jobs/"+download["pending"],auth(18),expected=202)

            def restart_worker():
                reopened = mini.MiniApp("", 1, mini.Choices(folder/"pc-one.sqlite"), first_trx)
                return device_module.Worker(http, origin, first["device_token"], reopened)

            first_worker = restart_worker()
            normal_post = first_worker.post

            async def lose_confirmation(path, data=None, **options):
                reply = await normal_post(path, data, **options)
                return None if path == result_url else reply

            first_worker.post = lose_confirmation
            assert not await first_worker.once()
            assert first_worker.outbox.next()[0] == download["pending"]
            receipt = await request("GET","/api/jobs/"+download["pending"],auth(18))
            assert receipt["state"] == "submitted"
            first_worker = restart_worker()
            assert not await first_worker.once()
            assert first_worker.outbox.next() is None
            first_worker.outbox.save("f"*32, {"state":"submitted"})
            assert not await first_worker.once()
            assert first_worker.outbox.next() is None
            assert sum(name == "download" for name, _ in first_trx.calls) == 1 and not second_trx.calls
            history_url = f"/api/downloads?device={pc}"
            await request("GET",history_url,auth(29),expected=404)
            history_job = await request("GET",history_url,auth(18),expected=202)
            assert history_job == await request("GET",history_url,auth(18),expected=202)
            assert await first_worker.once()
            history = await request("GET","/api/jobs/"+history_job["pending"],auth(18))
            assert len(history["downloads"]) == 1
            assert history["downloads"][0]["title"] == results["releases"][0]["title"]
            assert history["downloads"][0]["state"] == "submitted"
            assert "job_id" not in history["downloads"][0]
            assert sum(name == "download" for name, _ in first_trx.calls) == 1
            if args.download_fixture:
                print(json.dumps({"https":True,"accounts_isolated":True,"download_submissions":1,
                                  "receipts_recovered_after_restart":True,
                                  "native_download_bytes":await first_trx.check_bytes()}))
                return
            status_url = f"/api/download/{choice}?device={pc}"
            pending = await request("GET",status_url,auth(18),expected=202)
            assert pending == await request("GET",status_url,auth(18),expected=202)
            assert await first_worker.once()
            receipt = await request("GET","/api/jobs/"+pending["pending"],auth(18))
            assert receipt["state"] == "completed"
            await request("DELETE",f"/api/devices/{pc}",auth(29),expected=404)
            await request("DELETE",f"/api/devices/{pc}",auth(18))
            await request("POST","/device/heartbeat",first_worker.header,expected=401)
            print(json.dumps({"https":True,"bot_approval_link":True,"legacy_pairing":True,"accounts_isolated":True,
                              "receipts_recovered_after_restart":True,"identical_pending_requests_coalesced":True,
                              "download_submissions":1,"download_status":receipt["state"],"revoked":True}))
    finally:
        await server.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cert", required=True, type=Path)
    parser.add_argument("--key", required=True, type=Path)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--trx", type=Path, help="Use real TorrentX search without starting a download")
    modes.add_argument("--download-fixture", type=Path, help="Send a controlled CC0 file to the real native downloader")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        asyncio.run(verify(args, Path(directory)))
