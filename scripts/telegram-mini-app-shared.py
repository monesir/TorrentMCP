"""Shared Telegram Mini App gateway. Search and downloads run on paired PCs."""
import argparse
from contextlib import closing
import hashlib
import hmac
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

from telegram_catalog import Catalog, TMDB_TOKEN
from telegram_mini_app import JOB_ID, TOKEN, body, frontend, private_responses, register_menu, telegram_user

PAIR_ALPHABET = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ"
PAIR_PATTERN = re.compile(f"[{PAIR_ALPHABET}]{{10}}")
CREDENTIAL = re.compile(r"[a-zA-Z0-9_-]{43}")
LINK_TTL = 20 * 60
LINK_ID = re.compile(r"[a-zA-Z0-9_-]{32}")
BOT_USERNAME = re.compile(r"[A-Za-z0-9_]{5,32}")
JOB_DEADLINE = 320
JOB_RETENTION = 3600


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
    def __init__(self, token, path, bot_username=None):
        self.token = token
        self.path = path
        self.bot_username = bot_username
        self.bridge_key = digest("torrentx-telegram-link-v1:" + token)
        with closing(self.open()) as db, db:
            db.executescript("""
                CREATE TABLE IF NOT EXISTS pair_codes (
                    owner INTEGER PRIMARY KEY, digest TEXT UNIQUE NOT NULL, expires INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS device_links (
                    id TEXT PRIMARY KEY, name TEXT NOT NULL, digest TEXT UNIQUE NOT NULL,
                    expires INTEGER NOT NULL, owner INTEGER, approved INTEGER NOT NULL DEFAULT 0,
                    device_id TEXT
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

    async def start_link(self, request):
        if not self.bot_username:
            raise web.HTTPNotFound()
        data = await body(request)
        name, token = data.get("name"), data.get("token")
        if (not isinstance(token, str) or not CREDENTIAL.fullmatch(token)
                or not isinstance(name, str) or not 1 <= len(name.strip()) <= 64
                or not name.isprintable()):
            raise web.HTTPBadRequest()
        identifier = secrets.token_urlsafe(24)
        now = int(time.time())
        with closing(self.open()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            db.execute("DELETE FROM device_links WHERE expires<=?", (now,))
            if db.execute("SELECT count(*) FROM device_links WHERE device_id IS NULL").fetchone()[0] >= 2048:
                raise web.HTTPTooManyRequests()
            if db.execute("SELECT 1 FROM device_links WHERE digest=?", (digest(token),)).fetchone():
                raise web.HTTPConflict()
            db.execute("INSERT INTO device_links (id,name,digest,expires) VALUES (?,?,?,?)",
                       (identifier, name.strip(), digest(token), now + LINK_TTL))
        return web.json_response({"id":identifier, "expires_in":LINK_TTL,
                                  "url":f"https://t.me/{self.bot_username}?start=link_{identifier}"}, status=201)

    async def bot_link(self, request):
        auth = request.headers.get("Authorization", "")
        if not hmac.compare_digest(auth.encode(), f"Bearer {self.bridge_key}".encode()):
            raise web.HTTPUnauthorized()
        data = await body(request)
        identifier, owner = data.get("id"), data.get("owner")
        action = request.match_info["action"]
        if (not isinstance(identifier, str) or not LINK_ID.fullmatch(identifier)
                or type(owner) is not int or not 0 < owner < 2**63):
            raise web.HTTPBadRequest()
        with closing(self.open()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            row = db.execute("SELECT * FROM device_links WHERE id=? AND expires>?",
                             (identifier, int(time.time()))).fetchone()
            if row is None or row["owner"] not in (None, owner):
                raise web.HTTPNotFound()
            if action == "preview":
                if row["owner"] is None:
                    db.execute("UPDATE device_links SET owner=? WHERE id=?", (owner, identifier))
                return web.json_response({"name":row["name"], "approved":bool(row["approved"])})
            if row["owner"] != owner:
                raise web.HTTPNotFound()
            if not row["approved"]:
                existing = db.execute("SELECT count(*) FROM devices WHERE owner=?", (owner,)).fetchone()[0]
                reserved = db.execute("SELECT count(*) FROM device_links WHERE owner=? AND approved=1 "
                                      "AND device_id IS NULL AND expires>?",
                                      (owner, int(time.time()))).fetchone()[0]
                if existing + reserved >= 8:
                    raise web.HTTPConflict()
                db.execute("UPDATE device_links SET approved=1 WHERE id=?", (identifier,))
        return web.json_response({"approved":True})

    async def finish_link(self, request):
        data = await body(request)
        identifier, token = data.get("id"), data.get("token")
        if (not isinstance(identifier, str) or not LINK_ID.fullmatch(identifier)
                or not isinstance(token, str) or not CREDENTIAL.fullmatch(token)):
            raise web.HTTPBadRequest()
        credential = digest(token)
        now = int(time.time())
        with closing(self.open()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            row = db.execute("SELECT * FROM device_links WHERE id=? AND digest=? AND expires>?",
                             (identifier, credential, now)).fetchone()
            if row is None:
                raise web.HTTPNotFound()
            if not row["approved"]:
                return web.json_response({"state":"pending"}, status=202)
            device = row["device_id"]
            if device is None:
                if db.execute("SELECT count(*) FROM devices WHERE owner=?", (row["owner"],)).fetchone()[0] >= 8:
                    raise web.HTTPConflict()
                device = secrets.token_hex(16)
                db.execute("INSERT INTO devices VALUES (?,?,?,?,?)",
                           (device, row["owner"], row["name"], credential, now))
                db.execute("UPDATE device_links SET device_id=? WHERE id=?", (device, identifier))
            elif not db.execute("SELECT 1 FROM devices WHERE id=? AND digest=?", (device, credential)).fetchone():
                raise web.HTTPNotFound()
        return web.json_response({"state":"linked", "device_id":device})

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

    async def recent_downloads(self, request):
        owner = self.account(request)
        return self.enqueue(owner, request.query.get("device"), "recent_downloads", {})

    def enqueue(self, owner, device, action, payload, dedup=None):
        if not isinstance(device, str) or not JOB_ID.fullmatch(device):
            raise web.HTTPBadRequest()
        now = int(time.time())
        encoded = json.dumps(payload)
        with closing(self.open()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            device_row = db.execute("SELECT seen FROM devices WHERE id=? AND owner=?", (device, owner)).fetchone()
            if device_row is None:
                raise web.HTTPNotFound()
            if dedup:
                existing = db.execute("SELECT id FROM jobs WHERE device=? AND dedup=? AND created>?",
                                      (device, dedup, now - JOB_RETENTION)).fetchone()
                if existing:
                    return web.json_response({"pending":existing["id"]},status=202)
            if action in ("search", "status", "recent_downloads"):
                existing = db.execute("SELECT id FROM jobs WHERE device=? AND action=? AND payload=? "
                                      "AND result IS NULL AND created>? ORDER BY rowid LIMIT 1",
                                      (device, action, encoded, now - JOB_DEADLINE)).fetchone()
                if existing:
                    return web.json_response({"pending":existing["id"]},status=202)
            if now - device_row["seen"] > 20:
                raise web.HTTPServiceUnavailable(text="device_offline")
            db.execute("DELETE FROM jobs WHERE created<=?", (now - JOB_RETENTION,))
            busy = db.execute("SELECT count(*) FROM jobs WHERE device=? AND result IS NULL AND created>?",
                              (device, now - JOB_DEADLINE)).fetchone()[0]
            if busy >= 4:
                raise web.HTTPTooManyRequests()
            identifier = secrets.token_hex(16)
            db.execute("INSERT INTO jobs (id,device,action,payload,created,dedup) VALUES (?,?,?,?,?,?)",
                       (identifier, device, action, encoded, now, dedup))
        return web.json_response({"pending":identifier},status=202)

    async def job(self, request):
        owner = self.account(request)
        with closing(self.open()) as db:
            row = db.execute("SELECT jobs.* FROM jobs JOIN devices ON devices.id=jobs.device "
                             "WHERE jobs.id=? AND devices.owner=? AND jobs.created>?",
                             (request.match_info["id"], owner, int(time.time()) - JOB_RETENTION)).fetchone()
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
            cutoff = int(time.time()) - JOB_RETENTION
            changed = db.execute("UPDATE jobs SET result=? WHERE device=? AND id=? AND created>? "
                                 "AND claimed IS NOT NULL AND result IS NULL",
                                 (json.dumps(result), device, request.match_info["id"], cutoff)).rowcount
            if not changed:
                saved = db.execute("SELECT result FROM jobs WHERE id=? AND device=? AND created>?",
                                   (request.match_info["id"], device, cutoff)).fetchone()
                if not saved:
                    raise web.HTTPNotFound()
                if saved["result"] is None or json.loads(saved["result"]) != result:
                    raise web.HTTPConflict()
        return web.json_response({"ok":True})


def make_app(gateway, catalog=None):
    catalog = catalog if catalog is not None else Catalog(gateway.account, os.environ.get(TMDB_TOKEN, ""))
    app = web.Application(client_max_size=256 * 1024, middlewares=[private_responses])
    app.add_routes([
        web.get("/", frontend), web.get(r"/{name:app\.js|catalog\.js|style\.css}", frontend),
        web.get("/api/catalog", catalog.status),
        web.get(r"/api/catalog/{kind:movie|tv}", catalog.request),
        web.get(r"/api/catalog/{kind:movie|tv}/genres", catalog.request),
        web.get(r"/api/catalog/{kind:movie|tv}/{id}", catalog.request),
        web.get(r"/api/catalog/{kind:tv}/{id}/season/{season}", catalog.request),
        web.get("/api/devices", gateway.devices), web.delete("/api/devices/{id}", gateway.revoke),
        web.post("/api/pair-code", gateway.pair_code),
        web.post("/device/link/start", gateway.start_link), web.post("/device/link/finish", gateway.finish_link),
        web.post(r"/bot/link/{action:preview|approve}", gateway.bot_link),
        web.post("/api/search", gateway.search), web.post("/api/download", gateway.download),
        web.get("/api/download/{id}", gateway.status), web.get("/api/downloads", gateway.recent_downloads),
        web.get("/api/jobs/{id}", gateway.job),
        web.post("/device/pair", gateway.pair), web.post("/device/take", gateway.take),
        web.post("/device/heartbeat", gateway.heartbeat),
        web.post("/device/result/{id}", gateway.result),
    ])
    return app


def main():
    import asyncio

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--state", type=Path)
    parser.add_argument("--bot-username", default=os.environ.get("TORRENTX_TELEGRAM_BOT_USERNAME"),
                        help="Telegram bot username used for approval links")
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
    if args.bot_username and not BOT_USERNAME.fullmatch(args.bot_username):
        parser.error("Provide the bot username without @")
    if not args.state:
        parser.error("Provide --state")
    if bool(args.cert) != bool(args.key) or (not args.cert and args.bind not in ("127.0.0.1", "::1", "localhost")):
        parser.error("Use direct TLS or a loopback listener behind an HTTPS proxy")
    tls = None
    if args.cert:
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(args.cert, args.key)
    web.run_app(make_app(Gateway(token, args.state, args.bot_username)), host=args.bind, port=args.port, ssl_context=tls, access_log=None)


if __name__ == "__main__":
    main()
