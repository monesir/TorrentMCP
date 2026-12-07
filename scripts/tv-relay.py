"""TorrentX TV relay. The controller and each TV connect to one HTTPS origin."""
import argparse
import asyncio
from contextlib import suppress
import base64
from collections.abc import Mapping
from datetime import datetime, timezone
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import secrets
import sqlite3
import ssl
import time
from urllib.parse import urlsplit
from uuid import uuid4

from aiohttp import WSMsgType, web

MAX_SUBTITLE = 512 * 1024
START_TTL = 300
SESSION_TTL = 8 * 3600
TOKEN = re.compile(r"[a-zA-Z0-9_-]{32,256}")
TRACK_ID = re.compile(r"[a-zA-Z0-9_-]{1,64}")
LANGUAGE = re.compile(r"[a-zA-Z0-9-]{1,35}")
ERROR_CODE = re.compile(r"[a-z_]{1,64}")
TRANSITIONS = {
    "queued": {"accepted", "failed"},
    "accepted": {"accepted", "buffering", "playing", "failed"},
    "buffering": {"buffering", "playing", "paused", "failed"},
    "playing": {"playing", "paused", "buffering", "ended", "failed"},
    "paused": {"paused", "playing", "buffering", "ended", "failed"},
    "ended": set(), "failed": set(), "expired": set(),
}
CONTENT_TYPE = {"srt":"application/x-subrip", "vtt":"text/vtt", "ass":"text/x-ssa"}


def digest(token):
    return sha256(token.encode("ascii")).hexdigest()


def bearer(request):
    value = request.headers.get("Authorization", "")
    token = value.removeprefix("Bearer ")
    if token == value or not TOKEN.fullmatch(token):
        raise web.HTTPUnauthorized()
    return token


def string(data, key, limit):
    value = data.get(key)
    if not isinstance(value, str) or not value.strip() or len(value.encode("utf-8")) > limit:
        raise web.HTTPBadRequest()
    return value


def https(url):
    try:
        parts = urlsplit(url)
        return (parts.scheme == "https" and bool(parts.hostname) and parts.username is None
                and parts.password is None and not parts.fragment and
                not any(ord(character) <= 32 or ord(character) == 127 for character in url))
    except ValueError:
        return False


def integer(value):
    return type(value) is int and 0 <= value < 2**53


def json_reply(data, status=200):
    return web.json_response(data, status=status, headers={"Cache-Control":"no-store"})


async def body(request):
    try:
        data = await request.json()
    except (ValueError, UnicodeError):
        raise web.HTTPBadRequest() from None
    if not isinstance(data, dict):
        raise web.HTTPBadRequest()
    return data


class Relay:
    def __init__(self, db, controller_token, origin):
        self.db = db
        self.controller = controller_token
        self.origin = origin
        self.pair_code = None
        self.sockets = {}
        self.sessions = {}
        db.execute("CREATE TABLE IF NOT EXISTS tv_devices (id TEXT PRIMARY KEY, name TEXT NOT NULL, token_hash TEXT UNIQUE NOT NULL)")
        db.commit()

    def require_controller(self, request):
        if not secrets.compare_digest(bearer(request), self.controller):
            raise web.HTTPUnauthorized()

    def find_device(self, device_id):
        row = self.db.execute("SELECT id FROM tv_devices WHERE id = ?", (device_id,)).fetchone()
        return row is not None

    def cleanup(self):
        now = time.time()
        for key, session in list(self.sessions.items()):
            if now >= session["purge_at"]:
                del self.sessions[key]
            elif session["state"] == "queued" and now >= session["start_until"]:
                session["state"] = "expired"
                session["play"] = None
                session["assets"].clear()

    def view(self, session):
        return {k:session[k] for k in ("session_id","state","position_ms","error_code")} | {
            "online":session["device_id"] in self.sockets,
            "playback_confirmed":session["playback_confirmed"],
        }

    async def pair_code_request(self, request):
        self.require_controller(request)
        now = time.time()
        code = f"{secrets.randbelow(1_000_000):06d}"
        self.pair_code = (code, now + 300, 20)
        return json_reply({"code":code,"expires_in":300}, 201)

    async def pair(self, request):
        data = await body(request)
        name = string(data, "name", 80)
        code = string(data, "code", 6)
        current = self.pair_code
        if current is None or time.time() >= current[1] or current[2] <= 0:
            raise web.HTTPForbidden()
        if not secrets.compare_digest(code.encode("utf-8"), current[0].encode("ascii")):
            self.pair_code = (current[0], current[1], current[2] - 1)
            raise web.HTTPForbidden()
        if self.db.execute("SELECT count(*) FROM tv_devices").fetchone()[0] >= 64:
            raise web.HTTPConflict()
        self.pair_code = None
        identifier, token = uuid4().hex, secrets.token_urlsafe(32)
        with self.db:
            self.db.execute("INSERT INTO tv_devices VALUES (?, ?, ?)", (identifier, name, digest(token)))
        return json_reply({"device_id":identifier,"device_token":token}, 201)

    async def devices(self, request):
        self.require_controller(request)
        rows = self.db.execute("SELECT id,name FROM tv_devices ORDER BY name,id").fetchall()
        return json_reply({"devices":[{"device_id":key,"name":name,"online":key in self.sockets} for key,name in rows]})

    async def unpair(self, request):
        self.require_controller(request)
        device = request.match_info["device_id"]
        with self.db:
            changed = self.db.execute("DELETE FROM tv_devices WHERE id = ?", (device,)).rowcount
        if not changed:
            raise web.HTTPNotFound()
        socket = self.sockets.pop(device, None)
        for key, session in list(self.sessions.items()):
            if session["device_id"] == device:
                del self.sessions[key]
        if socket:
            await socket.close(code=1008)
        return web.Response(status=204)

    def subtitles(self, data, identifier):
        if not isinstance(data, list) or len(data) > 4:
            raise web.HTTPBadRequest()
        tracks, files, ids = [], {}, set()
        for item in data:
            if not isinstance(item, Mapping):
                raise web.HTTPBadRequest()
            key, lang, fmt = (string(item, k, limit) for k,limit in (("id",64),("language",35),("format",3)))
            selected = item.get("default", False)
            if (key in ids or not TRACK_ID.fullmatch(key) or not LANGUAGE.fullmatch(lang)
                    or fmt not in CONTENT_TYPE or type(selected) is not bool
                    or ("data" in item) == ("url" in item)):
                raise web.HTTPBadRequest()
            ids.add(key)
            if "data" in item:
                try:
                    content = base64.b64decode(string(item, "data", (MAX_SUBTITLE + 2) // 3 * 4), validate=True)
                    content.decode("utf-8")
                except (ValueError, UnicodeError):
                    raise web.HTTPBadRequest() from None
                if not 0 < len(content) <= MAX_SUBTITLE:
                    raise web.HTTPBadRequest()
                secret = secrets.token_urlsafe(32)
                files[(key, digest(secret))] = (fmt, content)
                url = f"{self.origin}/v1/subtitles/{identifier}/{key}/{secret}"
            else:
                url = string(item, "url", 8192)
                if not https(url):
                    raise web.HTTPBadRequest()
            tracks.append({"id":key,"language":lang,"format":fmt,"url":url,"default":selected})
        if sum(item["default"] for item in tracks) > 1:
            raise web.HTTPBadRequest()
        return tracks, files

    async def create(self, request):
        self.require_controller(request)
        data = await body(request)
        device = string(data, "device_id", 32)
        if not self.find_device(device):
            raise web.HTTPNotFound()
        title = string(data, "title", 200)
        media = data.get("media")
        start = data.get("start_ms", 0)
        if (not isinstance(media, dict) or media.get("source") != "debrid_direct"
                or not https(string(media, "url", 8192)) or not integer(start)):
            raise web.HTTPBadRequest()
        self.cleanup()
        if len(self.sessions) >= 128 or any(item["device_id"] == device and item["state"] == "queued"
                                             for item in self.sessions.values()):
            raise web.HTTPConflict()
        identifier = str(uuid4())
        tracks, assets = self.subtitles(data.get("subtitles", []), identifier)
        now = time.time()
        until = now + START_TTL
        expires = datetime.fromtimestamp(until, timezone.utc).isoformat().replace("+00:00", "Z")
        play = {"version":1,"type":"play","session_id":identifier,"expires_at":expires,
                "title":title,"media":{"source":"debrid_direct","url":media["url"]},
                "start_ms":start,"subtitles":tracks}
        session = {"session_id":identifier,"device_id":device,"state":"queued","seq":0,
                   "position_ms":None,"error_code":None,"start_until":until,"purge_at":now + SESSION_TTL,
                   "play":play,"assets":assets,"playback_confirmed":False}
        self.sessions[identifier] = session
        socket = self.sockets.get(device)
        if socket:
            await self.deliver(socket, play)
        return json_reply(self.view(session), 202)

    async def status(self, request):
        self.require_controller(request)
        self.cleanup()
        session = self.sessions.get(request.match_info["session_id"])
        if session is None:
            raise web.HTTPNotFound()
        return json_reply(self.view(session))

    async def subtitle(self, request):
        self.cleanup()
        match = request.match_info
        session = self.sessions.get(match["session_id"])
        token = match["token"]
        asset = session["assets"].get((match["track"],digest(token))) if session and TOKEN.fullmatch(token) else None
        if asset is None:
            raise web.HTTPNotFound()
        fmt, content = asset
        return web.Response(body=content, content_type=CONTENT_TYPE[fmt],
                            headers={"Cache-Control":"no-store","X-Content-Type-Options":"nosniff"})

    async def deliver(self, socket, play):
        try:
            await asyncio.wait_for(socket.send_json(play), 4)
        except (ValueError, TimeoutError, ConnectionError, RuntimeError):
            await socket.close()

    def update(self, device, data):
        if not isinstance(data, dict) or data.get("type") != "playback_state" or type(data.get("version")) is not int or data["version"] != 1:
            return
        self.cleanup()
        identifier = data.get("session_id")
        session = self.sessions.get(identifier) if isinstance(identifier, str) else None
        seq, state = data.get("seq"), data.get("state")
        if (not session or session["device_id"] != device or not integer(seq) or seq <= session["seq"]
                or not isinstance(state, str) or state not in TRANSITIONS[session["state"]]):
            return
        pos, code = data.get("position_ms"), data.get("error_code")
        if (pos is not None and not integer(pos)) or (state == "failed" and
                (not isinstance(code, str) or not ERROR_CODE.fullmatch(code))):
            return
        session.update(seq=seq, state=state, position_ms=pos, error_code=code if state == "failed" else None)
        if state == "playing":
            session["playback_confirmed"] = True
        session["play"] = None

    async def connect(self, request):
        token_hash = digest(bearer(request))
        row = self.db.execute("SELECT id FROM tv_devices WHERE token_hash = ?", (token_hash,)).fetchone()
        if row is None:
            raise web.HTTPUnauthorized()
        device = row[0]
        socket = web.WebSocketResponse(heartbeat=25, max_msg_size=16384, compress=False)
        await socket.prepare(request)
        if not self.find_device(device):
            await socket.close(code=1008)
            return socket
        previous = self.sockets.get(device)
        self.sockets[device] = socket
        try:
            if previous:
                await previous.close()
            self.cleanup()
            for session in list(self.sessions.values()):
                if session["device_id"] == device and session["state"] == "queued":
                    await self.deliver(socket, session["play"])
            async for msg in socket:
                if self.sockets.get(device) is not socket:
                    break
                if msg.type == WSMsgType.TEXT:
                    try:
                        self.update(device, msg.json())
                    except ValueError:
                        continue
        finally:
            if self.sockets.get(device) is socket:
                self.sockets.pop(device, None)
        return socket

    async def stop(self, _app):
        for socket in list(self.sockets.values()):
            await socket.close(code=1001)


def make_app(db, token, origin):
    relay = Relay(db, token, origin)
    app = web.Application(client_max_size=3 * 1024 * 1024)
    app.add_routes([
        web.post("/v1/controller/pair-code", relay.pair_code_request),
        web.get("/v1/controller/devices", relay.devices),
        web.delete("/v1/controller/devices/{device_id}", relay.unpair),
        web.post("/v1/controller/sessions", relay.create),
        web.get("/v1/controller/sessions/{session_id}", relay.status),
        web.post("/v1/tv/pair", relay.pair),
        web.get("/v1/tv/connect", relay.connect),
        web.get("/v1/subtitles/{session_id}/{track}/{token}", relay.subtitle),
    ])
    async def expire_sessions(_app):
        async def clean_periodically():
            while True:
                relay.cleanup()
                await asyncio.sleep(10)

        task = asyncio.create_task(clean_periodically())
        try:
            yield
        finally:
            task.cancel()
            with suppress(asyncio.CancelledError):
                await task

    app.cleanup_ctx.append(expire_sessions)
    app.on_shutdown.append(relay.stop)
    return app


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--origin", required=True, help="Public HTTPS origin, without a path")
    parser.add_argument("--state", type=Path, required=True, help="SQLite file for paired devices")
    parser.add_argument("--bind", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8765)
    parser.add_argument("--cert", type=Path)
    parser.add_argument("--key", type=Path)
    args = parser.parse_args()
    token = os.environ.pop("TORRENTX_TV_CONTROLLER_TOKEN", "")
    if not TOKEN.fullmatch(token):
        parser.error("Set TORRENTX_TV_CONTROLLER_TOKEN to a random token of at least 32 characters")
    if not https(args.origin):
        parser.error("--origin must be an HTTPS origin")
    parsed = urlsplit(args.origin)
    if parsed.path not in ("", "/") or parsed.query:
        parser.error("--origin must exclude a path and query")
    if bool(args.cert) != bool(args.key) or (not args.cert and args.bind not in ("localhost", "127.0.0.1", "::1")):
        parser.error("Use --cert and --key for direct TLS, or put loopback behind an HTTPS reverse proxy")
    tls = None
    if args.cert:
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.minimum_version = ssl.TLSVersion.TLSv1_2
        tls.load_cert_chain(args.cert, args.key)
    db = sqlite3.connect(args.state)
    try:
        web.run_app(make_app(db, token, args.origin.rstrip("/")), host=args.bind, port=args.port,
                    ssl_context=tls, access_log=None)
    finally:
        db.close()


if __name__ == "__main__":
    main()
