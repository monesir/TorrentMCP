"""Shared Telegram Mini App gateway. Search and downloads run on paired PCs."""
import argparse
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import sqlite3
import ssl
import time
from urllib.parse import urlsplit

from aiohttp import web

from telegram_mini_app import JOB_ID, TOKEN, body, frontend, private_responses, register_menu, telegram_user

PAIR_ALPHABET = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ"
PAIR_PATTERN = re.compile(f"[{PAIR_ALPHABET}]{{10}}")
CREDENTIAL = re.compile(r"[a-zA-Z0-9_-]{43}")
JOB_DEADLINE = 320


def digest(text):
    return hashlib.sha256(text.encode("ascii")).hexdigest()


def https_origin(raw):
    try:
        p = urlsplit(raw)
        return (p.scheme == "https" and p.hostname and p.username is None and p.password is None
                and p.path in ("", "/") and not p.query and not p.fragment)
    except ValueError:
        return False


class Gateway:
    def __init__(self, token, path):
        self.token = token
        self.path = path
        with closing(self.open()) as db, db:
            db.executescript("""
                CREATE TABLE IF NOT EXISTS pair_codes (
                    owner INTEGER PRIMARY KEY, digest TEXT UNIQUE NOT NULL, expires INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS devices (
                    id TEXT PRIMARY KEY, owner INTEGER NOT NULL, name TEXT NOT NULL,
                    digest TEXT UNIQUE NOT NULL, seen INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS owner_devices ON devices(owner);
                CREATE TABLE IF NOT EXISTS jobs (
                    id TEXT PRIMARY KEY, device TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
                    action TEXT NOT NULL, payload TEXT NOT NULL, created INTEGER NOT NULL,
                    claimed INTEGER, result TEXT, dedup TEXT, UNIQUE(device, dedup)
                );
                CREATE INDEX IF NOT EXISTS device_jobs ON jobs(device, created);
            """)

    def open(self):
        db = sqlite3.connect(self.path)
        db.row_factory = sqlite3.Row
        db.execute("PRAGMA foreign_keys=ON")
        return db

    def account(self, request):
        owner = telegram_user(request.headers.get("X-Telegram-Init-Data"), self.token, time.time())
        if owner is None:
            raise web.HTTPUnauthorized()
        return owner

    def device(self, db, request):
        auth = request.headers.get("Authorization", "")
        token = auth.removeprefix("Bearer ")
        if token == auth or not CREDENTIAL.fullmatch(token):
            raise web.HTTPUnauthorized()
        row = db.execute("SELECT id FROM devices WHERE digest=?", (digest(token),)).fetchone()
        if row is None:
            raise web.HTTPUnauthorized()
        return row["id"]

    async def pair_code(self, request):
        owner = self.account(request)
        with closing(self.open()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            now = int(time.time())
            row = db.execute("SELECT expires FROM pair_codes WHERE owner=?", (owner,)).fetchone()
            if row and row["expires"] > now + 290:
                raise web.HTTPTooManyRequests()
            db.execute("DELETE FROM pair_codes WHERE expires<=?", (now,))
            code = "".join(secrets.choice(PAIR_ALPHABET) for _ in range(10))
            db.execute("INSERT OR REPLACE INTO pair_codes VALUES (?,?,?)", (owner, digest(code), now + 300))
        return web.json_response({"code":code,"expires_in":300})

    async def pair(self, request):
        data = await body(request)
        raw, name = data.get("code"), data.get("name")
        code = raw.replace("-", "").strip().upper() if isinstance(raw, str) else ""
        if not PAIR_PATTERN.fullmatch(code) or not isinstance(name, str) or not 1 <= len(name.strip()) <= 64:
            raise web.HTTPBadRequest()
        with closing(self.open()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            now = int(time.time())
            row = db.execute("DELETE FROM pair_codes WHERE digest=? AND expires>? RETURNING owner",
                             (digest(code), now)).fetchone()
            if row is None:
                raise web.HTTPForbidden()
            owner = row["owner"]
            if db.execute("SELECT count(*) FROM devices WHERE owner=?", (owner,)).fetchone()[0] >= 8:
                raise web.HTTPConflict()
            identifier, token = secrets.token_hex(16), secrets.token_urlsafe(32)
            db.execute("INSERT INTO devices VALUES (?,?,?,?,?)", (identifier, owner, name.strip(), digest(token), now))
        return web.json_response({"device_id":identifier,"device_token":token}, status=201)

    async def devices(self, request):
        owner = self.account(request)
        now = int(time.time())
        with closing(self.open()) as db:
            rows = db.execute("SELECT id,name,seen FROM devices WHERE owner=? ORDER BY name,id", (owner,)).fetchall()
        return web.json_response({"devices":[{"id":r["id"],"name":r["name"],"online":now-r["seen"] <= 20} for r in rows]})

    async def revoke(self, request):
        owner = self.account(request)
        with closing(self.open()) as db, db:
            removed = db.execute("DELETE FROM devices WHERE id=? AND owner=?",
                                 (request.match_info["id"], owner)).rowcount
        if not removed:
            raise web.HTTPNotFound()
        return web.json_response({"revoked":True})

    async def search(self, request):
        owner = self.account(request)
        data = await body(request)
        query, category = data.get("query"), data.get("category", "movies")
        if (not isinstance(query, str) or not 1 <= len(query.strip()) <= 180
                or category not in ("movies","tv","anime")):
            raise web.HTTPBadRequest()
        return self.enqueue(owner, data.get("device"), "search", {"query":query.strip(),"category":category})

    async def download(self, request):
        owner = self.account(request)
        data = await body(request)
        choice, allow = data.get("id"), data.get("allow_provider_download", False)
        if not isinstance(choice, str) or not JOB_ID.fullmatch(choice) or type(allow) is not bool:
            raise web.HTTPBadRequest()
        return self.enqueue(owner, data.get("device"), "download",
                            {"id":choice,"allow_provider_download":allow}, f"{choice}:{int(allow)}")

    async def status(self, request):
        owner = self.account(request)
        choice = request.match_info["id"]
        if not JOB_ID.fullmatch(choice):
            raise web.HTTPBadRequest()
        return self.enqueue(owner, request.query.get("device"), "status", {"id":choice})

    def enqueue(self, owner, device, action, payload, dedup=None):
        if not isinstance(device, str) or not JOB_ID.fullmatch(device):
            raise web.HTTPBadRequest()
        now = int(time.time())
        with closing(self.open()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            device_row = db.execute("SELECT seen FROM devices WHERE id=? AND owner=?", (device, owner)).fetchone()
            if device_row is None:
                raise web.HTTPNotFound()
            if dedup:
                existing = db.execute("SELECT id FROM jobs WHERE device=? AND dedup=? AND created>?",
                                      (device, dedup, now - 3600)).fetchone()
                if existing:
                    return web.json_response({"pending":existing["id"]},status=202)
            if now - device_row["seen"] > 20:
                raise web.HTTPServiceUnavailable(text="device_offline")
            db.execute("DELETE FROM jobs WHERE created<=?", (now - 3600,))
            busy = db.execute("SELECT count(*) FROM jobs WHERE device=? AND result IS NULL AND created>?",
                              (device, now - JOB_DEADLINE)).fetchone()[0]
            if busy >= 4:
                raise web.HTTPTooManyRequests()
            identifier = secrets.token_hex(16)
            db.execute("INSERT INTO jobs (id,device,action,payload,created,dedup) VALUES (?,?,?,?,?,?)",
                       (identifier, device, action, json.dumps(payload), now, dedup))
        return web.json_response({"pending":identifier},status=202)

    async def job(self, request):
        owner = self.account(request)
        with closing(self.open()) as db:
            row = db.execute("SELECT jobs.* FROM jobs JOIN devices ON devices.id=jobs.device "
                             "WHERE jobs.id=? AND devices.owner=? AND jobs.created>?",
                             (request.match_info["id"], owner, int(time.time()) - 3600)).fetchone()
        if row is None:
            raise web.HTTPNotFound()
        if row["result"] is not None:
            return web.json_response(json.loads(row["result"]))
        if time.time() - row["created"] >= JOB_DEADLINE:
            if row["claimed"] is not None and row["action"] == "download":
                return web.json_response({"state":"submission_unknown"})
            raise web.HTTPGatewayTimeout()
        return web.json_response({"pending":row["id"]}, status=202)

    async def take(self, request):
        with closing(self.open()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            device = self.device(db, request)
            now = int(time.time())
            db.execute("UPDATE devices SET seen=? WHERE id=?", (now, device))
            row = db.execute("SELECT id,action,payload FROM jobs WHERE device=? AND claimed IS NULL AND created>? "
                             "ORDER BY rowid LIMIT 1", (device, now - JOB_DEADLINE)).fetchone()
            if row is None:
                return web.json_response({"job":None})
            db.execute("UPDATE jobs SET claimed=? WHERE id=?", (now, row["id"]))
        return web.json_response({"job":{"id":row["id"],"action":row["action"],"payload":json.loads(row["payload"])}})

    async def heartbeat(self, request):
        with closing(self.open()) as db, db:
            device = self.device(db, request)
            db.execute("UPDATE devices SET seen=? WHERE id=?", (int(time.time()), device))
        return web.json_response({"ok":True})

    async def result(self, request):
        data = await body(request)
        result = data.get("value")
        if not isinstance(result, dict):
            raise web.HTTPBadRequest()
        with closing(self.open()) as db, db:
            device = self.device(db, request)
            changed = db.execute("UPDATE jobs SET result=? WHERE device=? AND id=? AND claimed IS NOT NULL AND result IS NULL",
                                 (json.dumps(result), device, request.match_info["id"])).rowcount
            if not changed:
                saved = db.execute("SELECT result FROM jobs WHERE id=? AND device=?",
                                   (request.match_info["id"], device)).fetchone()
                if not saved:
                    raise web.HTTPNotFound()
                if saved["result"] is None or json.loads(saved["result"]) != result:
                    raise web.HTTPConflict()
        return web.json_response({"ok":True})


def make_app(gateway):
    app = web.Application(client_max_size=256 * 1024, middlewares=[private_responses])
    app.add_routes([
        web.get("/", frontend), web.get(r"/{name:app\.js|style\.css}", frontend),
        web.get("/api/devices", gateway.devices), web.delete("/api/devices/{id}", gateway.revoke),
        web.post("/api/pair-code", gateway.pair_code),
        web.post("/api/search", gateway.search), web.post("/api/download", gateway.download),
        web.get("/api/download/{id}", gateway.status), web.get("/api/jobs/{id}", gateway.job),
        web.post("/device/pair", gateway.pair), web.post("/device/take", gateway.take),
        web.post("/device/heartbeat", gateway.heartbeat),
        web.post("/device/result/{id}", gateway.result),
    ])
    return app


def main():
    import asyncio

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--state", type=Path)
    parser.add_argument("--origin")
    parser.add_argument("--register-menu", action="store_true", help="Set the default menu of the existing bot")
    parser.add_argument("--bind", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8768)
    parser.add_argument("--cert", type=Path)
    parser.add_argument("--key", type=Path)
    args = parser.parse_args()
    token = os.environ.pop(TOKEN, "")
    if not re.fullmatch(r"[0-9]+:[A-Za-z0-9_-]+", token):
        parser.error(f"Set {TOKEN} to the existing bot token")
    if args.register_menu:
        if not https_origin(args.origin or ""):
            parser.error("Provide one stable HTTPS --origin")
        try:
            asyncio.run(register_menu(token, None, args.origin))
        except (OSError, RuntimeError, ValueError, TimeoutError):
            parser.exit(1, "Could not confirm the Telegram menu update\n")
        return
    if not args.state:
        parser.error("Provide --state")
    if bool(args.cert) != bool(args.key) or (not args.cert and args.bind not in ("127.0.0.1", "::1", "localhost")):
        parser.error("Use direct TLS or a loopback listener behind an HTTPS proxy")
    tls = None
    if args.cert:
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(args.cert, args.key)
    web.run_app(make_app(Gateway(token, args.state)), host=args.bind, port=args.port, ssl_context=tls, access_log=None)


if __name__ == "__main__":
    main()
