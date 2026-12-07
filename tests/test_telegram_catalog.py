import hashlib
import hmac
import importlib.util
import json
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import AsyncMock
from urllib.parse import urlencode

from aiohttp.test_utils import TestClient, TestServer

SCRIPTS = Path(__file__).resolve().parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))
from telegram_catalog import Catalog

spec = importlib.util.spec_from_file_location("telegram_gateway", SCRIPTS / "telegram-mini-app-shared.py")
gateway = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gateway)

TOKEN = "1234:catalog_fixture"


class CatalogTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        app_gateway = gateway.Gateway(TOKEN, Path(directory.name) / "state.sqlite")
        self.catalog = Catalog(app_gateway.account, "test-tmdb-token")
        self.catalog.fetch = AsyncMock()
        self.client = TestClient(TestServer(gateway.make_app(app_gateway, self.catalog)))
        await self.client.start_server()
        self.addAsyncCleanup(self.client.close)
        init = {"auth_date": str(int(time.time())), "user": json.dumps({"id": 9})}
        secret = hmac.digest(b"WebAppData", TOKEN.encode(), hashlib.sha256)
        fields = "\n".join(f"{key}={value}" for key, value in sorted(init.items())).encode()
        init["hash"] = hmac.digest(secret, fields, hashlib.sha256).hex()
        self.headers = {"X-Telegram-Init-Data": urlencode(init)}

    async def test_requires_telegram_account_and_hides_token(self):
        response = await self.client.get("/api/catalog/movie")
        self.assertEqual(response.status, 401)
        self.catalog.fetch.assert_not_called()
        response = await self.client.get("/api/catalog", headers=self.headers)
        self.assertEqual(await response.json(), {"enabled": True})
        self.catalog.token = ""
        response = await self.client.get("/api/catalog", headers=self.headers)
        self.assertEqual(await response.json(), {"enabled": False})
        response = await self.client.get("/api/catalog/movie", headers=self.headers)
        self.assertEqual(response.status, 404)

    async def test_browse_with_filters_and_search_by_title(self):
        self.catalog.fetch.return_value = {
            "total_pages": 4,
            "results": [
                {"id": 123, "title": "فيلم", "original_title": "Film", "poster_path": "/abc123.jpg"},
                {"id": 456, "title": "Filtered", "adult": True},
            ],
        }
        response = await self.client.get("/api/catalog/movie?genre=12&year=2004&page=2", headers=self.headers)
        self.assertEqual(response.status, 200)
        self.catalog.fetch.assert_awaited_once_with(
            "/discover/movie", page=2, include_adult="false", primary_release_year=2004, with_genres=12)
        body = await response.json()
        self.assertEqual((body["page"], body["pages"]), (2, 4))
        self.assertEqual([entry["id"] for entry in body["items"]], [123])
        self.assertEqual(body["items"][0]["poster"], "https://image.tmdb.org/t/p/w342/abc123.jpg")
        response = await self.client.get("/api/catalog/movie?q=Film", headers=self.headers)
        self.assertEqual(response.status, 200)
        self.catalog.fetch.assert_awaited_with("/search/movie", page=1, include_adult="false", query="Film")

    async def test_exact_series_and_special_episode_ids(self):
        self.catalog.fetch.side_effect = [
            {"id": 81, "name": "", "original_name": "Test TV", "poster_path": "/../../test.jpg",
             "seasons": [{"id": 20, "season_number": 0, "name": "خاص"}]},
            {"episodes": [{"id": 333, "episode_number": 2, "name": "الحلقة الخاصة"}]},
        ]
        response = await self.client.get("/api/catalog/tv/81", headers=self.headers)
        show = await response.json()
        self.assertEqual(show["title"], "Test TV")
        self.assertIsNone(show["poster"])
        self.assertEqual(show["seasons"], [{"id": 20, "number": 0, "name": "خاص"}])
        response = await self.client.get("/api/catalog/tv/81/season/0", headers=self.headers)
        season = await response.json()
        self.assertEqual(season["episodes"], [{"id": 333, "number": 2, "name": "الحلقة الخاصة"}])
        self.catalog.fetch.assert_awaited_with("/tv/81/season/0")
        response = await self.client.get("/api/catalog/tv/81/season/-1", headers=self.headers)
        self.assertEqual(response.status, 400)

    async def test_serves_catalog_script_with_existing_frontend(self):
        response = await self.client.get("/")
        self.assertIn("/catalog.js", await response.text())
        response = await self.client.get("/catalog.js")
        self.assertEqual(response.status, 200)
        self.assertIn("catalogChoose", await response.text())
