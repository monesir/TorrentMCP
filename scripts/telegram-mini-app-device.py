"""Connect a user's TorrentX installation to the shared Mini App."""
import argparse
import asyncio
from contextlib import closing, suppress
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import ssl
import time
from urllib.parse import urlsplit
import webbrowser

from aiohttp import ClientError, ClientSession, ClientTimeout, TCPConnector, ThreadedResolver, web

from telegram_mini_app import Choices, JOB_ID, MiniApp, ToolError, TorrentX

# Each worker's private database belongs to a single linked device.
LOCAL_OWNER = 1
# The gateway retains a job for an hour. Late results can be discarded locally.
RESULT_TTL = 3600


class GatewayError(RuntimeError):
    pass


class ResultOutbox:
    def __init__(self, choices, token):
        self.choices = choices
        self.device = hashlib.sha256(token.encode("ascii")).hexdigest()
        with closing(choices.open()) as db, db:
            db.execute("""CREATE TABLE IF NOT EXISTS result_outbox (
                device TEXT NOT NULL, job TEXT NOT NULL, receipt TEXT NOT NULL, created INTEGER NOT NULL,
                PRIMARY KEY (device, job)
            )""")

    def save(self, job, result):
        with closing(self.choices.open()) as db, db:
            now = int(time.time())
            db.execute("DELETE FROM result_outbox WHERE created<=?", (now - RESULT_TTL,))
            db.execute("INSERT OR IGNORE INTO result_outbox VALUES (?,?,?,?)",
                       (self.device, job, json.dumps(result), now))

    def next(self):
        with closing(self.choices.open()) as db:
            row = db.execute("SELECT job,receipt FROM result_outbox WHERE device=? AND created>? "
                             "ORDER BY rowid LIMIT 1", (self.device, int(time.time()) - RESULT_TTL)).fetchone()
        return (row[0], json.loads(row[1])) if row is not None else None

    def remove(self, job):
        with closing(self.choices.open()) as db, db:
            db.execute("DELETE FROM result_outbox WHERE device=? AND job=?", (self.device, job))


class Worker:
    def __init__(self, http, origin, token, mini):
        self.http = http
        self.origin = origin.rstrip("/")
        self.header = {"Authorization":f"Bearer {token}"}
        self.mini = mini
        self.outbox = ResultOutbox(mini.choices, token)

    async def post(self, path, data=None, *, terminal=()):
        try:
            async with self.http.post(self.origin + path, headers=self.header, json=data,
                                      allow_redirects=False) as response:
                if response.status in (401, 403):
                    raise GatewayError("Device authorization failed. Pair the device again.")
                if response.status in terminal:
                    return {"retired":True}
                if response.status != 200:
                    return None
                result = await response.json()
                return result if isinstance(result, dict) else None
        except (ClientError, TimeoutError, ValueError):
            return None

    async def heartbeat(self):
        while True:
            await asyncio.sleep(5)
            await self.post("/device/heartbeat")

    async def dispatch(self, job):
        args = job.get("payload")
        if not isinstance(args, dict):
            return {"error":"invalid_request"}
        kind = job.get("action")
        try:
            if kind == "search":
                return await self.mini.search_releases(LOCAL_OWNER, args)
            if kind == "download":
                return await self.mini.submit_choice(LOCAL_OWNER, args)
            if kind == "status":
                return await self.mini.choice_status(LOCAL_OWNER, args.get("id"))
            if kind == "recent_downloads":
                return {"downloads":self.mini.choices.recent(LOCAL_OWNER)}
        except web.HTTPNotFound:
            return {"error":"choice_expired"}
        except web.HTTPConflict:
            return {"error":"provider_confirmation_required"}
        except web.HTTPBadRequest:
            return {"error":"invalid_request"}
        except web.HTTPTooManyRequests:
            return {"error":"device_busy"}
        except (web.HTTPBadGateway, ToolError, OSError):
            return {"error":"torrentx_unavailable"}
        return {"error":"unsupported_operation"}

    async def deliver_result(self):
        next_result = self.outbox.next()
        if next_result is None:
            return
        identifier, receipt = next_result
        answer = await self.post(f"/device/result/{identifier}", {"value":receipt},
                                 terminal=(400, 404, 409, 413))
        if answer and (answer.get("ok") is True or answer.get("retired") is True):
            self.outbox.remove(identifier)

    async def once(self):
        # Replay results first. Taking a fresh job can never replay an acknowledged operation.
        await self.deliver_result()
        response = await self.post("/device/take")
        job = response.get("job") if response else None
        if not isinstance(job, dict):
            return False
        identifier = job.get("id")
        if not isinstance(identifier, str) or not JOB_ID.fullmatch(identifier):
            raise GatewayError("Gateway returned an invalid job")
        result = await self.dispatch(job)
        self.outbox.save(identifier, result)
        await self.deliver_result()
        return True

    async def run(self):
        beat = asyncio.create_task(self.heartbeat())
        try:
            while True:
                if not await self.once():
                    await self.mini.resume_ready()
                    await asyncio.sleep(2)
        finally:
            beat.cancel()
            with suppress(asyncio.CancelledError, GatewayError):
                await beat


def settings(path):
    data = json.loads(path.read_text(encoding="utf-8"))
    if (not isinstance(data, dict) or not isinstance(data.get("device_id"), str)
            or not JOB_ID.fullmatch(data["device_id"])
            or not isinstance(data.get("device_token"), str)
            or not re.fullmatch(r"[a-zA-Z0-9_-]{43}", data["device_token"])):
        raise GatewayError("Invalid local device configuration")
    return data


async def pair(http, origin, path, device_name, open_browser):
    if path.exists():
        raise GatewayError("This device is already paired. Start it without --pair.")
    path.parent.mkdir(parents=True, exist_ok=True)
    token = secrets.token_urlsafe(32)
    try:
        async with http.post(origin + "/device/link/start", json={"name":device_name,"token":token},
                             allow_redirects=False) as response:
            if response.status != 201:
                raise GatewayError("The gateway could not create a Telegram approval link")
            link = await response.json()
        identifier, url, lifetime = link.get("id"), link.get("url"), link.get("expires_in")
        if (not isinstance(identifier, str) or not re.fullmatch(r"[A-Za-z0-9_-]{32}", identifier)
                or not isinstance(url, str) or not re.fullmatch(
                    r"https://t[.]me/[A-Za-z0-9_]{5,32}[?]start=link_" + re.escape(identifier), url)
                or type(lifetime) is not int or not 1 <= lifetime <= 1200):
            raise GatewayError("The gateway returned an invalid Telegram approval link")
    except (ClientError, TimeoutError, ValueError):
        raise GatewayError("Could not reach the HTTPS gateway") from None
    print("Open this link in Telegram and press Approve:", url, flush=True)
    if open_browser:
        with suppress(webbrowser.Error, OSError):
            await asyncio.to_thread(webbrowser.open, url)
    deadline = asyncio.get_running_loop().time() + lifetime
    while asyncio.get_running_loop().time() < deadline:
        try:
            async with http.post(origin + "/device/link/finish", json={"id":identifier,"token":token},
                                 allow_redirects=False) as response:
                if response.status in (404, 409):
                    raise GatewayError("The pairing link expired or the account has no free device slots")
                if response.status == 200:
                    result = await response.json()
                    device_id = result.get("device_id")
                    if not isinstance(device_id, str) or not JOB_ID.fullmatch(device_id):
                        raise GatewayError("The gateway returned an invalid device ID")
                    break
        except (ClientError, TimeoutError, ValueError):
            pass
        await asyncio.sleep(2)
    else:
        raise GatewayError("Telegram approval expired. Run --pair again for a new link.")
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as output:
        json.dump({"origin":origin,"device_id":device_id,"device_token":token}, output)


async def start(args, origin):
    tls = ssl.create_default_context(cafile=args.ca_file)
    # Use system DNS so the connector follows the same Windows resolver as the OS.
    connector = TCPConnector(ssl=tls, resolver=ThreadedResolver())
    async with ClientSession(connector=connector, timeout=ClientTimeout(total=12)) as http:
        if args.pair:
            await pair(http, origin, args.state, args.name, not args.no_browser)
        config = settings(args.state)
        if config.get("origin") != origin:
            raise GatewayError("This device was paired with a different HTTPS gateway")
        choices = Choices(args.state.with_suffix(".choices.sqlite"))
        mini = MiniApp("", LOCAL_OWNER, choices, TorrentX(args.trx), args.output_dir,
                       download_client=args.download_client)
        worker = Worker(http, origin, config["device_token"], mini)
        if await worker.post("/device/heartbeat"):
            print("TorrentX device connected", flush=True)
        else:
            print("Gateway unreachable. Waiting to reconnect.", flush=True)
        await worker.run()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--origin", required=True, help="TorrentX shared HTTPS origin")
    parser.add_argument("--state", type=Path, required=True, help="Private local device settings file")
    parser.add_argument("--trx", type=Path, required=True, help="Absolute path to torrentx.exe")
    parser.add_argument("--output-dir", type=Path)
    parser.add_argument("--download-client", choices=("aria2", "idm", "fdm", "qbittorrent"),
                        help="Override the TorrentX download client for this device")
    parser.add_argument("--pair", action="store_true", help="Pair this device by approving its link in Telegram")
    parser.add_argument("--no-browser", action="store_true", help="Print the link without opening a browser")
    parser.add_argument("--name", default="My PC")
    parser.add_argument("--ca-file", type=Path, help="Optional trusted CA PEM for a private test gateway")
    args = parser.parse_args()
    origin = args.origin.rstrip("/")
    url = urlsplit(origin)
    if (url.scheme != "https" or not url.hostname or url.username is not None
            or url.password is not None or url.path or url.query or url.fragment):
        parser.error("--origin must be an HTTPS origin")
    if not args.trx.is_absolute() or not args.trx.is_file():
        parser.error("--trx must be an absolute executable path")
    if args.output_dir is not None and not args.output_dir.is_absolute():
        parser.error("--output-dir must be absolute")
    try:
        asyncio.run(start(args, origin))
    except KeyboardInterrupt:
        pass
    except GatewayError as error:
        parser.exit(1, f"{error}\n")
    except (OSError, ValueError):
        parser.exit(1, "Could not open the local device settings or HTTPS configuration\n")


if __name__ == "__main__":
    main()
