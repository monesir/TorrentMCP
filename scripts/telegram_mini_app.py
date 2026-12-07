"""Private Telegram release picker and TorrentX download API."""
import argparse
import asyncio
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
from urllib.parse import parse_qsl, urlsplit

from aiohttp import ClientSession, web

WEB = Path(__file__).resolve().parents[1] / "web" / "telegram-mini-app"
TOKEN = "TORRENTX_TELEGRAM_BOT_TOKEN"
CACHE = {"cached", "not_cached", "unknown", "not_checkable"}
JOB_ID = re.compile(r"[a-f0-9]{32}")
SEARCH_LIMIT = 40
CHOICE_TTL = 3600
DOWNLOAD_HISTORY_TTL = 7 * 86400
DOWNLOAD_HISTORY_LIMIT = 30


def telegram_user(raw, token, now):
    if not raw or len(raw) > 8192:
        return None
    try:
        pairs = parse_qsl(raw, strict_parsing=True, encoding="utf-8", errors="strict", max_num_fields=24)
        fields = dict(pairs)
        if len(fields) != len(pairs):
            return None
        supplied = bytes.fromhex(fields.pop("hash"))
        body = "\n".join(f"{name}={value}" for name, value in sorted(fields.items()))
        secret = hmac.digest(b"WebAppData", token.encode(), "sha256")
        if not hmac.compare_digest(supplied, hmac.digest(secret, body.encode(), "sha256")):
            return None
        if not -30 <= now - int(fields["auth_date"]) <= CHOICE_TTL:
            return None
        user = json.loads(fields["user"])["id"]
        return user if type(user) is int and user > 0 else None
    except (ValueError, KeyError, TypeError, UnicodeError):
        return None


class ToolError(RuntimeError):
    pass


class TorrentX:
    def __init__(self, exe):
        self.exe = exe

    async def call(self, name, arguments):
        env = dict(os.environ)
        env.pop(TOKEN, None)
        process = await asyncio.create_subprocess_exec(
            str(self.exe), "mcp", env=env, stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL,
            limit=4 * 1024 * 1024,
        )

        async def rpc(identifier, method, params):
            data = {"jsonrpc":"2.0","id":identifier,"method":method,"params":params}
            process.stdin.write((json.dumps(data, ensure_ascii=False) + "\n").encode())
            await process.stdin.drain()
            while line := await process.stdout.readline():
                reply = json.loads(line)
                if reply.get("id") == identifier:
                    if isinstance(reply.get("result"), dict):
                        return reply["result"]
                    break
            raise ToolError("TorrentX did not return a tool response")

        try:
            async with asyncio.timeout(145):
                await rpc(1, "initialize", {"protocolVersion":"2025-06-18","capabilities":{},
                                           "clientInfo":{"name":"torrentx-telegram","version":"1"}})
                reply = await rpc(2, "tools/call", {"name":name,"arguments":arguments})
                value = reply.get("structuredContent")
                if value is None:
                    content = reply.get("content", [])
                    if content and isinstance(content[0], dict):
                        value = json.loads(content[0].get("text", "null"))
                if isinstance(value, dict):
                    return value
                raise ToolError("TorrentX returned an invalid result")
        except (OSError, TimeoutError, ValueError, AttributeError, TypeError):
            raise ToolError("Could not confirm the TorrentX operation") from None
        finally:
            process.stdin.close()
            if process.returncode is None:
                try:
                    await asyncio.wait_for(process.wait(), 3)
                except TimeoutError:
                    process.kill()
                    await process.wait()


class Choices:
    def __init__(self, path):
        self.path = path
        with closing(self.open()) as db, db:
            db.execute("""CREATE TABLE IF NOT EXISTS choices (
                id TEXT PRIMARY KEY, owner INTEGER NOT NULL, expires INTEGER NOT NULL,
                reference TEXT NOT NULL, cache TEXT NOT NULL, receipt TEXT
            )""")
            db.execute("""CREATE TABLE IF NOT EXISTS choice_details (
                id TEXT PRIMARY KEY REFERENCES choices(id) ON DELETE CASCADE,
                title TEXT, submitted_at INTEGER
            )""")
            db.execute("CREATE INDEX IF NOT EXISTS choices_receipts ON choices(owner) WHERE receipt IS NOT NULL")

    def open(self):
        db = sqlite3.connect(self.path)
        db.execute("PRAGMA foreign_keys=ON")
        return db

    def save(self, owner, rows):
        with closing(self.open()) as db, db:
            now = int(time.time())
            db.execute("DELETE FROM choices WHERE expires<=? AND id NOT IN "
                       "(SELECT id FROM choice_details WHERE submitted_at>?)", (now, now - DOWNLOAD_HISTORY_TTL))
            # Search results expire separately from download receipts.
            db.execute("DELETE FROM choices WHERE id IN (SELECT id FROM choices WHERE owner=? AND receipt IS NULL "
                       "ORDER BY expires DESC,rowid DESC LIMIT -1 OFFSET 960)", (owner,))
            results = []
            for row in rows[:SEARCH_LIMIT]:
                if not isinstance(row, dict) or not isinstance(row.get("title"), str):
                    continue
                ref = row.get("reference")
                if not isinstance(ref, dict) or not isinstance(ref.get("uri"), str):
                    continue
                if ref.get("kind") not in ("magnet", "http"):
                    continue
                cache = row.get("cache")
                state = cache.get("status") if isinstance(cache, dict) else None
                state = state if isinstance(state, str) and state in CACHE else "unknown"
                identifier = secrets.token_hex(16)
                db.execute("INSERT INTO choices VALUES (?, ?, ?, ?, ?, NULL)",
                           (identifier, owner, now + CHOICE_TTL, json.dumps(ref), state))
                title = row["title"][:420]
                db.execute("INSERT INTO choice_details (id,title) VALUES (?,?)", (identifier, title))
                specs = row.get("claimed", {})
                specs = {k: specs[k] for k in ("resolution","release_source","source_format","video_codec")
                         if isinstance(specs, dict) and k in specs}
                size = cache.get("size_bytes") if isinstance(cache, dict) else None
                results.append({"id":identifier,"title":title,"specs":specs,
                                "size_bytes":size if type(size) is int else row.get("size_bytes"),
                                "cache":state,"seeders":row.get("seeders")})
            return results

    def claim(self, identifier, owner, allow_uncached):
        with closing(self.open()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            row = db.execute("SELECT reference, cache, receipt FROM choices "
                             "WHERE id=? AND owner=? AND expires>?",
                             (identifier, owner, int(time.time()))).fetchone()
            if row is None:
                raise web.HTTPNotFound()
            ref, cache, receipt = row
            if receipt is not None:
                existing = json.loads(receipt)
                # A provider-confirmed cache miss can be submitted anew only
                # after the owner has explicitly approved cloud preparation.
                if existing.get("state") != "cache_miss" or not allow_uncached:
                    return None, existing
            if cache != "cached" and not allow_uncached:
                raise web.HTTPConflict(text="provider_confirmation_required")
            db.execute("UPDATE choices SET receipt=? WHERE id=?",
                       (json.dumps({"state":"submission_unknown"}), identifier))
            db.execute("INSERT INTO choice_details (id,submitted_at) VALUES (?,?) "
                       "ON CONFLICT(id) DO UPDATE SET submitted_at=coalesce(choice_details.submitted_at,excluded.submitted_at)",
                       (identifier, int(time.time())))
            return json.loads(ref), None

    def receipt(self, identifier, value):
        with closing(self.open()) as db, db:
            db.execute("UPDATE choices SET receipt=? WHERE id=?", (json.dumps(value), identifier))

    def tracked(self, db, owner, identifier=None):
        now = int(time.time())
        # Look up an older download receipt without extending the release's submission window.
        query = ("SELECT c.id,c.receipt,d.title,d.submitted_at,c.expires FROM choices c "
                 "LEFT JOIN choice_details d ON d.id=c.id WHERE c.owner=? AND c.receipt IS NOT NULL "
                 "AND (c.expires>? OR d.submitted_at>?)")
        args = (owner, now, now - DOWNLOAD_HISTORY_TTL)
        if identifier is not None:
            return db.execute(query + " AND c.id=?", (*args, identifier)).fetchone()
        return db.execute(query + " ORDER BY coalesce(d.submitted_at,c.expires-?) DESC,c.rowid DESC "
                          "LIMIT ?", (*args, CHOICE_TTL, DOWNLOAD_HISTORY_LIMIT)).fetchall()

    def recent(self, owner):
        with closing(self.open()) as db:
            rows = self.tracked(db, owner)
        now = int(time.time())
        return [{"id":identifier,"title":title,"submitted_at":submitted_at,
                 **history_receipt(tracked_receipt(raw, expires, now))}
                for identifier, raw, title, submitted_at, expires in rows]

    def pending(self, owner):
        with closing(self.open()) as db:
            rows = db.execute("SELECT id,receipt FROM choices WHERE owner=? AND expires>? "
                              "AND receipt IS NOT NULL AND json_extract(receipt,'$.state')='waiting_provider'",
                              (owner, int(time.time()))).fetchall()
        return [(identifier, raw, job) for identifier, raw in rows if (job := json.loads(raw)).get("job_id")]

    def claim_resume(self, identifier, old_receipt):
        with closing(self.open()) as db, db:
            return db.execute("UPDATE choices SET receipt=? WHERE id=? AND receipt=? AND expires>?",
                              (json.dumps({"state":"submission_unknown"}), identifier, old_receipt,
                               int(time.time()))).rowcount == 1

    def status(self, identifier, owner):
        with closing(self.open()) as db:
            row = self.tracked(db, owner, identifier)
        if row is None:
            raise web.HTTPNotFound()
        return tracked_receipt(row[1], row[4], int(time.time()))


async def body(request):
    try:
        data = await request.json()
    except (ValueError, UnicodeError):
        raise web.HTTPBadRequest() from None
    if not isinstance(data, dict):
        raise web.HTTPBadRequest()
    return data


def public_receipt(value):
    state = value.get("state")
    if state not in ("failed","submitted","completed","waiting_provider","needs_selection",
                     "provider_ready","cache_miss","submission_unknown","cancelled"):
        state = "submission_unknown"
    result = {"state":state}
    progress = value.get("download_progress")
    if state in ("submitted", "submission_unknown") and isinstance(progress, dict):
        phase = progress.get("state")
        if phase in ("submitted", "downloading", "download_failed", "completed"):
            if phase != "completed" or value.get("completion_confirmed") is True:
                result["state"] = phase
            total, done = progress.get("files_total"), progress.get("files_completed")
            if type(total) is int and type(done) is int and 0 <= done <= total and total > 0:
                result.update(files_total=total, files_completed=done)
    identifier = value.get("job_id")
    if isinstance(identifier, str) and JOB_ID.fullmatch(identifier):
        result["job_id"] = identifier
    return result


def tracked_receipt(raw, expires, now):
    receipt = json.loads(raw)
    if receipt.get("state") == "waiting_provider" and expires <= now:
        receipt["state"] = "provider_wait_expired"
    return receipt


def history_receipt(value):
    return {field:value[field] for field in ("state","files_total","files_completed") if field in value}


class MiniApp:
    def __init__(self, token, owner, choices, trx, output_dir=None, *, download_client=None):
        self.token = token
        self.owner = owner
        self.choices = choices
        self.trx = trx
        self.output_dir = output_dir
        self.download_client = download_client
        self.searching = False
        self.submitting = False

    def download_options(self):
        options = {"service":"torbox"}
        if self.output_dir:
            options["output_dir"] = str(self.output_dir)
        if self.download_client:
            options["client"] = self.download_client
        return options

    def authorize(self, request):
        current = telegram_user(request.headers.get("X-Telegram-Init-Data"), self.token, time.time())
        if current != self.owner:
            raise web.HTTPUnauthorized()
        return current

    def selection_id(self, value):
        if not isinstance(value, str) or not JOB_ID.fullmatch(value):
            raise web.HTTPBadRequest()
        return value

    async def search(self, request):
        owner = self.authorize(request)
        return web.json_response(await self.search_releases(owner, await body(request)))

    async def search_releases(self, owner, data):
        query = data.get("query")
        category = data.get("category", "movies")
        if (not isinstance(query, str) or not 1 <= len(query.strip()) <= 180
                or category not in ("movies","tv","anime")):
            raise web.HTTPBadRequest()
        if self.searching:
            raise web.HTTPTooManyRequests()
        self.searching = True
        try:
            query = query.strip()
            result = await self.trx.call("search", {
                "search":{"query":query,"category":category},
                "analysis":{"target":{"title":query}},
                "cache":{"service":"torbox","mode":"prefer"},
                "max_results":SEARCH_LIMIT,
            })
            report = result.get("result")
            if not isinstance(report, dict) or not isinstance(report.get("results", []), list):
                raise ToolError("TorrentX returned no search report")
            rows = self.choices.save(owner, report.get("results", []))
            failures = report.get("source_failures", {})
            return {"releases":rows,"partial":report.get("partial") is True or bool(failures),
                    "failed":result.get("status") == "failed","total":report.get("results_total", len(rows))}
        except ToolError:
            raise web.HTTPBadGateway() from None
        finally:
            self.searching = False

    async def magnet(self, reference):
        if (reference["kind"] == "magnet" and reference["uri"].startswith("magnet:?")):
            return {"kind":"magnet","uri":reference["uri"]}
        result = await self.trx.call("torrent_files", {"reference":reference,"view":"full"})
        report = result.get("result")
        views = [report, result]
        if isinstance(report, dict):
            views.insert(0, report.get("torrent"))
        for view in views:
            if not isinstance(view, dict):
                continue
            hash_value = view.get("info_hash_v1")
            resolved = view.get("resolved_reference")
            if isinstance(resolved, dict) and resolved.get("kind") == "magnet" and isinstance(resolved.get("uri"),str):
                return {"kind":"magnet","uri":resolved["uri"]}
            if isinstance(hash_value, str) and re.fullmatch(r"[a-fA-F0-9]{40}", hash_value):
                return {"kind":"magnet","uri":"magnet:?xt=urn:btih:" + hash_value}
        raise ToolError("Could not resolve the selected torrent")

    async def download(self, request):
        owner = self.authorize(request)
        return web.json_response(await self.submit_choice(owner, await body(request)))

    async def submit_choice(self, owner, data):
        identifier = self.selection_id(data.get("id"))
        allow = data.get("allow_provider_download", False)
        if type(allow) is not bool:
            raise web.HTTPBadRequest()
        if self.submitting:
            raise web.HTTPTooManyRequests()
        self.submitting = True
        try:
            reference, existing = self.choices.claim(identifier, owner, allow)
            if existing is not None:
                return existing
            try:
                magnet = await self.magnet(reference)
            except ToolError:
                receipt = {"state":"failed"}
            else:
                try:
                    result = await self.trx.call("download", {"reference":magnet, "download":self.download_options(),
                                                              "allow_provider_download":allow})
                    receipt = public_receipt(result)
                except ToolError:
                    receipt = {"state":"submission_unknown"}
            self.choices.receipt(identifier, receipt)
            return receipt
        finally:
            self.submitting = False

    async def resume_ready(self):
        if self.submitting:
            return
        self.submitting = True
        try:
            for identifier, stored, job in self.choices.pending(self.owner):
                try:
                    checked = await self.trx.call("execution_status", {"job_id":job["job_id"]})
                except ToolError:
                    continue
                if checked.get("state") == "needs_selection":
                    self.choices.receipt(identifier, {"state":"needs_selection","job_id":job["job_id"]})
                    continue
                transfer = checked.get("transfer_id")
                if (checked.get("state") != "provider_ready" or checked.get("service") != "torbox"
                        or not isinstance(transfer, str) or not re.fullmatch(r"[a-zA-Z0-9_-]{1,128}", transfer)):
                    continue
                if not self.choices.claim_resume(identifier, stored):
                    continue
                try:
                    result = await self.trx.call("download", {
                        "reference":{"kind":"provider_transfer","id":transfer,"service":"torbox"},
                        "download":self.download_options(),
                    })
                    receipt = public_receipt(result)
                    if receipt["state"] == "waiting_provider":
                        receipt = {"state":"submission_unknown"}
                except ToolError:
                    receipt = {"state":"submission_unknown"}
                self.choices.receipt(identifier, receipt)
        finally:
            self.submitting = False

    async def recent_downloads(self, request):
        owner = self.authorize(request)
        return web.json_response({"downloads":self.choices.recent(owner)})

    async def status(self, request):
        owner = self.authorize(request)
        return web.json_response(await self.choice_status(owner, request.match_info["id"]))

    async def choice_status(self, owner, identifier):
        identifier = self.selection_id(identifier)
        saved = self.choices.status(identifier, owner)
        if saved.get("job_id") and saved["state"] not in (
            "completed","failed","download_failed","cache_miss","cancelled","waiting_provider",
            "needs_selection","provider_wait_expired"
        ):
            try:
                current = public_receipt(await self.trx.call("execution_status", {"job_id":saved["job_id"]}))
                # A refresh can fail transiently, and local download receipts may
                # only attest submission. Keep the known receipt in either case.
                if current["state"] not in ("failed","submission_unknown"):
                    saved = {**saved, **current}
                    self.choices.receipt(identifier, saved)
            except ToolError:
                pass
        return saved


@web.middleware
async def private_responses(request, handler):
    response = await handler(request)
    response.headers["Cache-Control"] = "no-store"
    response.headers["Referrer-Policy"] = "no-referrer"
    response.headers["X-Content-Type-Options"] = "nosniff"
    return response


async def frontend(request):
    return web.FileResponse(WEB / request.match_info.get("name", "index.html"),
                            headers={"Content-Security-Policy":"default-src 'self'; script-src 'self' https://telegram.org; "
                                                               "style-src 'self'; img-src 'self' https://image.tmdb.org "
                                                               "https://www.themoviedb.org; object-src 'none'; base-uri 'none'"})


def make_app(mini):
    app = web.Application(client_max_size=16 * 1024, middlewares=[private_responses])
    app.add_routes([web.get("/", frontend), web.get(r"/{name:app\.js|catalog\.js|style\.css}", frontend),
                    web.post("/api/search", mini.search), web.post("/api/download", mini.download),
                    web.get("/api/download/{id}", mini.status),
                    web.get("/api/downloads", mini.recent_downloads)])
    async def provider_poll(_app):
        async def monitor():
            while True:
                await asyncio.sleep(12)
                await mini.resume_ready()

        task = asyncio.create_task(monitor())
        try:
            yield
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)

    app.cleanup_ctx.append(provider_poll)
    return app


async def register_menu(token, owner, origin):
    async with ClientSession() as client:
        async with client.post(f"https://api.telegram.org/bot{token}/setChatMenuButton",
                               json={**({"chat_id":owner} if owner is not None else {}),"menu_button":{"type":"web_app","text":"ابحث عن فيلم",
                                                                   "web_app":{"url":origin}}}, timeout=15) as response:
            if response.status != 200 or (await response.json()).get("ok") is not True:
                raise RuntimeError("Telegram did not confirm the chat menu button")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--owner-file", type=Path, required=True, help="Existing paired bot owner.json")
    parser.add_argument("--origin", help="Reachable HTTPS Mini App URL, required for --register-menu")
    parser.add_argument("--register-menu", action="store_true")
    parser.add_argument("--trx", type=Path)
    parser.add_argument("--state", type=Path)
    parser.add_argument("--output-dir", type=Path)
    parser.add_argument("--bind", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8768)
    parser.add_argument("--cert", type=Path)
    parser.add_argument("--key", type=Path)
    args = parser.parse_args()
    token = os.environ.pop(TOKEN, "")
    if not re.fullmatch(r"[0-9]+:[A-Za-z0-9_-]+", token):
        parser.error(f"Set {TOKEN} to the paired bot token")
    owner = json.loads(args.owner_file.read_text(encoding="utf-8-sig"))["user_id"]
    if type(owner) is not int or owner <= 0:
        parser.error("Invalid paired owner")
    if args.register_menu:
        url = urlsplit(args.origin or "")
        if (url.scheme != "https" or not url.hostname or url.username or url.password
                or url.path not in ("", "/") or url.query or url.fragment):
            parser.error("--origin must be a reachable HTTPS origin")
        try:
            asyncio.run(register_menu(token, owner, args.origin))
        except (OSError, RuntimeError, ValueError, TimeoutError):
            parser.exit(1, "Could not confirm the Telegram menu update\n")
        return
    if not args.trx or not args.trx.is_absolute() or not args.trx.is_file() or not args.state:
        parser.error("Provide an absolute --trx executable and a --state path")
    if args.output_dir and not args.output_dir.is_absolute():
        parser.error("--output-dir must be absolute")
    if bool(args.cert) != bool(args.key) or (not args.cert and args.bind not in ("127.0.0.1","::1","localhost")):
        parser.error("Use direct TLS or keep the HTTP listener on loopback behind HTTPS")
    tls = None
    if args.cert:
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(args.cert, args.key)
    mini = MiniApp(token, owner, Choices(args.state), TorrentX(args.trx), args.output_dir)
    web.run_app(make_app(mini), host=args.bind, port=args.port, ssl_context=tls, access_log=None)


if __name__ == "__main__":
    main()
