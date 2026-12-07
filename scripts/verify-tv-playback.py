"""Exercise the TV relay over TLS using the compiled TorrentX MCP executable."""
import argparse
import asyncio
import importlib.util
import json
import os
from pathlib import Path
import secrets
import sqlite3
import ssl
import subprocess
import sys
import tempfile

from aiohttp import ClientSession, TCPConnector, WSServerHandshakeError, web

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "skills/torrentx"))
from telegram_bridge import reply_to_request


def load_relay():
    path = Path(__file__).with_name("tv-relay.py")
    spec = importlib.util.spec_from_file_location("tv_relay", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


async def bind(app, port, tls):
    runner = web.AppRunner(app, access_log=None)
    await runner.setup()
    await web.TCPSite(runner, "127.0.0.1", port, ssl_context=tls).start()
    return runner


async def verify(exe, assets, cert, key, port, directory, ffmpeg=None):
    relay = load_relay()
    tls_server = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls_server.load_cert_chain(cert, key)
    tls_client = ssl.create_default_context(cafile=cert)
    controller = secrets.token_urlsafe(32)
    auth = {"Authorization": f"Bearer {controller}"}
    origin = f"https://127.0.0.1:{port}"
    source = f"https://127.0.0.1:{port + 1}"
    media = b"Known bytes from an independent HTTPS media origin."
    if ffmpeg:
        fixture = directory / "source.mp4"
        subprocess.run([str(ffmpeg), "-v", "error", "-f", "lavfi", "-i",
                        "color=c=red:s=64x64:r=10:d=1", "-c:v", "mpeg4", str(fixture)],
                       capture_output=True, check=True, timeout=20)
        media = fixture.read_bytes()
    state_calls = []
    async def serve_media(request):
        state_calls.append(request.remote)
        return web.Response(body=media, content_type="video/mp4")
    media_app = web.Application()
    media_app.router.add_get("/fixture.mp4", serve_media)
    source_runner = await bind(media_app, port + 1, tls_server)
    db = sqlite3.connect(directory / "tv.sqlite")
    relay_runner = await bind(relay.make_app(db, controller, origin), port, tls_server)
    profile = directory / "profile"
    profile.mkdir()
    (profile / "tv-relay.json").write_text(json.dumps({
        "url":origin,"token":controller,"ca_file":str(cert),
    }), encoding="utf-8")
    mcp = await asyncio.create_subprocess_exec(
        str(exe), "--assets", str(assets), "mcp", cwd=directory,
        env=dict(os.environ, TORRENTX_CONFIG_DIR=str(profile)),
        stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, limit=2 * 1024 * 1024,
    )
    rpc_id = 0
    async def call(method, params):
        nonlocal rpc_id
        rpc_id += 1
        request = {"jsonrpc":"2.0","method":method,"id":rpc_id,"params":params}
        mcp.stdin.write((json.dumps(request) + "\n").encode())
        await mcp.stdin.drain()
        response = json.loads(await asyncio.wait_for(mcp.stdout.readline(), 20))
        assert response.get("id") == rpc_id and "error" not in response, response
        return response["result"]
    async def tool(**arguments):
        result = await call("tools/call", {"name":"play_on_tv","arguments":arguments})
        return result["structuredContent"]
    subtitle = directory / "arabic.srt"
    subtitle.write_text("1\n00:00:00,000 --> 00:00:02,000\nمرحبا\n", encoding="utf-8")
    try:
        await call("initialize", {"protocolVersion":"2025-06-18","capabilities":{},
                                  "clientInfo":{"name":"tv-integration","version":"1"}})
        tools = await call("tools/list", {})
        assert sum(item["name"] == "play_on_tv" for item in tools["tools"]) == 1
        async with ClientSession(connector=TCPConnector(ssl=tls_client)) as admin, \
                ClientSession(connector=TCPConnector(ssl=tls_client)) as tv:
            async with admin.get(origin + "/v1/controller/devices") as response:
                assert response.status == 401
            async def pair(name):
                async with admin.post(origin + "/v1/controller/pair-code", headers=auth) as response:
                    assert response.status == 201
                    code = (await response.json())["code"]
                async with tv.post(origin + "/v1/tv/pair", json={"code":code,"name":name}) as response:
                    assert response.status == 201
                    paired = await response.json()
                async with tv.post(origin + "/v1/tv/pair", json={"code":code,"name":name}) as response:
                    assert response.status == 403
                return paired
            paired, outsider = await pair("Living Room"), await pair("Other TV")
            device, token = paired["device_id"], paired["device_token"]
            devices = await tool(action="list_devices")
            assert {"device_id":device,"name":"Living Room","online":False} in devices["devices"], devices
            receipt = await tool(action="play", device_id=device, title="Controlled playback",
                                 direct_url=source + "/fixture.mp4", start_ms=155,
                                 subtitles=[{"id":"ar","language":"ar","format":"srt",
                                             "default":True,"path":str(subtitle)}])
            assert receipt["state"] == "queued" and receipt["online"] is False, receipt
            assert receipt["playback_confirmed"] is False
            assert source not in json.dumps(receipt) and token not in json.dumps(receipt)
            identifier = receipt["session_id"]
            def event(seq, state, position=155):
                return {"version":1,"type":"playback_state","session_id":identifier,
                        "seq":seq,"state":state,"position_ms":position}
            async with tv.ws_connect(origin + "/v1/tv/connect",
                                     headers={"Authorization":f"Bearer {outsider['device_token']}"}) as wrong:
                await wrong.send_json(event(1, "accepted"))
            assert (await tool(action="status", session_id=identifier))["state"] == "queued"
            pending = await tool(action="status", session_id=identifier, wait_ms=50)
            assert pending["wait_outcome"] == "deadline" and pending["playback_confirmed"] is False
            tv_auth = {"Authorization":f"Bearer {token}"}
            async with tv.ws_connect(origin + "/v1/tv/connect", headers=tv_auth) as first:
                play = await first.receive_json(timeout=5)
                assert play["session_id"] == identifier and play["start_ms"] == 155
                assert play["media"] == {"source":"debrid_direct","url":source + "/fixture.mp4"}
            async with tv.ws_connect(origin + "/v1/tv/connect", headers=tv_auth) as player:
                assert await player.receive_json(timeout=5) == play
                track = play["subtitles"][0]
                assert track["language"] == "ar" and track["default"]
                async with tv.get(track["url"]) as response:
                    assert response.status == 200 and await response.read() == subtitle.read_bytes()
                async with tv.get(track["url"] + "wrong") as response:
                    assert response.status == 404
                async with tv.get(play["media"]["url"]) as response:
                    received = await response.read()
                    assert response.status == 200 and received == media
                assert len(state_calls) == 1
                await player.send_json(event(1, "accepted"))
                await player.send_json(event(2, "buffering"))
                loop = asyncio.get_running_loop()
                replies = []

                class FixtureAgent:
                    def ask(self, chat, text, cursor):
                        assert chat == 9 and text == "شغّل النسخة المختارة على تلفزيون الصالة"
                        receipt = asyncio.run_coroutine_threadsafe(
                            tool(action="status", session_id=identifier, wait_ms=3000), loop
                        ).result(timeout=8)
                        assert receipt["state"] == "playing" and receipt["playback_confirmed"]
                        assert receipt["position_ms"] == 200
                        return "بدأ التشغيل على تلفزيون الصالة."

                class FixtureTelegram:
                    def send(self, chat, message, text):
                        replies.append((chat, message, text))

                delivery = asyncio.create_task(asyncio.to_thread(
                    reply_to_request, FixtureAgent(), None, FixtureTelegram(), 9, 12,
                    "شغّل النسخة المختارة على تلفزيون الصالة",
                ))
                await asyncio.sleep(.1)
                assert not delivery.done()
                if ffmpeg:
                    frame = await asyncio.to_thread(
                        subprocess.run,
                        [str(ffmpeg), "-v", "error", "-i", "pipe:0", "-frames:v", "1",
                         "-pix_fmt", "rgb24", "-f", "rawvideo", "pipe:1"],
                        input=received, capture_output=True, check=True, timeout=15,
                    )
                    assert len(frame.stdout) == 64 * 64 * 3
                await player.send_json(event(3, "playing", 200))
                await player.send_json(event(2, "paused", 5))
                await delivery
                assert replies == [(9, 12, "بدأ التشغيل على تلفزيون الصالة.")]
                await player.send_json(event(4, "paused", 200))
                for _ in range(10):
                    paused = await tool(action="status", session_id=identifier)
                    if paused["state"] == "paused":
                        break
                    await asyncio.sleep(.05)
                assert paused["state"] == "paused" and paused["playback_confirmed"], paused
                async with admin.delete(origin + f"/v1/controller/devices/{device}", headers=auth) as response:
                    assert response.status == 204
                await player.receive(timeout=5)
                assert player.closed
            try:
                async with tv.ws_connect(origin + "/v1/tv/connect", headers=tv_auth):
                    raise AssertionError("revoked TV connected")
            except WSServerHandshakeError as error:
                assert error.status == 401
        return {"https_wss":True,"direct_media_from_other_origin":True,"arabic_subtitle_bytes":subtitle.stat().st_size,
                "retry_only_before_acceptance":True,"remote_state":"playing","stale_state_ignored":True,
                "device_revoked":True,"telegram_bridge_reply":True,"harness_simulated":True,
                "fixture_first_frame_decoded":ffmpeg is not None}
    finally:
        try:
            mcp.stdin.close()
            await asyncio.wait_for(mcp.wait(), 10)
        finally:
            if mcp.returncode is None:
                mcp.kill()
                await mcp.wait()
            await relay_runner.cleanup()
            db.close()
            await source_runner.cleanup()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for argument in ("exe","assets","cert","key"):
        parser.add_argument("--" + argument, type=Path, required=True)
    parser.add_argument("--port", type=int, default=8765)
    parser.add_argument("--ffmpeg", type=Path, help="Decode the first frame before the fixture TV reports playback")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="torrentx-tv-test-") as temp:
        report = asyncio.run(verify(args.exe.resolve(), args.assets.resolve(), args.cert.resolve(),
                                    args.key.resolve(), args.port, Path(temp), args.ffmpeg))
    print(json.dumps(report))


if __name__ == "__main__":
    main()
