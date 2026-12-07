"""Authenticated TMDB metadata for the shared Telegram Mini App."""
import asyncio
import re

from aiohttp import ClientError, ClientSession, ClientTimeout, web

TMDB_TOKEN = "TORRENTX_TMDB_TOKEN"
TMDB_API = "https://api.themoviedb.org/3"
POSTER = re.compile(r"/[A-Za-z0-9]+\.(?:jpg|png)")


def number(value, minimum, maximum):
    if not re.fullmatch(r"[0-9]{1,10}", value) or not minimum <= int(value) <= maximum:
        raise web.HTTPBadRequest()
    return int(value)


def title(data, kind):
    localized, original = ("title", "original_title") if kind == "movie" else ("name", "original_name")
    date = data.get("release_date" if kind == "movie" else "first_air_date") or ""
    image = data.get("poster_path") or ""
    return {
        "id": data["id"],
        "kind": kind,
        "title": data.get(localized) or data.get(original) or "",
        "original_title": data.get(original) or data.get(localized) or "",
        "year": date[:4],
        "poster": "https://image.tmdb.org/t/p/w342" + image if POSTER.fullmatch(image) else None,
    }


class Catalog:
    def __init__(self, account, token):
        self.account = account
        self.token = token

    async def fetch(self, path, **params):
        try:
            async with ClientSession(timeout=ClientTimeout(total=8)) as client:
                async with client.get(TMDB_API + path, params={"language": "ar-SA", **params},
                                      headers={"Authorization": f"Bearer {self.token}"},
                                      allow_redirects=False) as response:
                    if response.status == 404:
                        raise web.HTTPNotFound()
                    if response.status != 200:
                        raise web.HTTPBadGateway()
                    return await response.json()
        except (ClientError, asyncio.TimeoutError, ValueError):
            raise web.HTTPBadGateway() from None

    async def status(self, request):
        self.account(request)
        return web.json_response({"enabled": bool(self.token)})

    async def request(self, request):
        self.account(request)
        if not self.token:
            raise web.HTTPNotFound()
        kind = request.match_info["kind"]
        if request.path.endswith("/genres"):
            data = await self.fetch(f"/genre/{kind}/list")
            return web.json_response({"genres": data.get("genres", [])})
        if "season" in request.match_info:
            media_id = number(request.match_info["id"], 1, 2147483647)
            season = number(request.match_info["season"], 0, 999)
            data = await self.fetch(f"/tv/{media_id}/season/{season}")
            return web.json_response({
                "episodes": [{"id": e["id"], "number": e["episode_number"], "name": e["name"]}
                             for e in data.get("episodes", [])],
            })
        if "id" in request.match_info:
            media_id = number(request.match_info["id"], 1, 2147483647)
            data = await self.fetch(f"/{kind}/{media_id}")
            return web.json_response({
                **title(data, kind),
                "overview": data.get("overview", ""),
                "genres": [genre["name"] for genre in data.get("genres", [])],
                "seasons": [{"id": s["id"], "number": s["season_number"], "name": s["name"]}
                            for s in data.get("seasons", [])],
            })
        query = request.query.get("q", "").strip()
        if len(query) > 180:
            raise web.HTTPBadRequest()
        page = number(request.query.get("page", "1"), 1, 500)
        year = request.query.get("year", "")
        params = {"page": page, "include_adult": "false"}
        if year:
            params["primary_release_year" if kind == "movie" else "first_air_date_year"] = number(year, 1870, 2100)
        if query:
            params["query"] = query
        elif request.query.get("genre"):
            params["with_genres"] = number(request.query["genre"], 1, 1000000)
        data = await self.fetch(f"/{'search' if query else 'discover'}/{kind}", **params)
        return web.json_response({
            "items": [title(item, kind) for item in data.get("results", []) if not item.get("adult")],
            "page": page,
            "pages": min(500, data["total_pages"]),
        })
