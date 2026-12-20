"""Exercise all six wire endpoints on a separately built production image."""

import base64
import json
import sys
import threading
import time
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import ClassVar
from urllib.parse import parse_qs, urlsplit

KEY = Path("/run/secrets/indexer").read_text().strip()
BASE = "http://127.0.0.1:9696"
FIXTURES = Path(__file__).parent / "fixtures"
CAPS = (FIXTURES / "torznab-caps.xml").read_text()
GOLDEN = (
    (FIXTURES / "torznab-tvsearch.xml")
    .read_text()
    .replace("http://prowlarr.example.invalid:9696", BASE + "/gateway")
    .replace("REDACTED", KEY)
)
ITEM = GOLDEN[GOLDEN.index("<item>") : GOLDEN.index("</item>") + 7]
HASH = "0123456789abcdef0123456789abcdef01234567"
V2 = "1220" + "23" * 32
TORRENT = b"d4:infod4:name7:exampleee"
SEARCH = {
    "media": {
        "canonicalId": "0194f000-0000-7000-8000-000000000001",
        "domain": "MEDIA_DOMAIN_ANIME",
        "externalIds": [{"provider": "tvdb", "value": "1234", "confidence": 1}],
    },
    "episode": {"episodeNumber": 5, "seasonNumber": 1},
    "searchTitle": "Example Series",
    "maxResults": 5,
}


class Handler(BaseHTTPRequestHandler):
    mode = "ok"
    requests: ClassVar[list] = []
    invalid: ClassVar[list[str]] = []

    def log_message(self, *_):
        pass

    def do_GET(self):
        url = urlsplit(self.path)
        if url.path.startswith("/files/"):
            if (
                url.query
                or self.headers.get("X-Api-Key")
                or self.server.server_port != 9696
            ):
                self.invalid.append("static file received credentials or a query")
                self.reply(401)
            elif url.path == "/files/release.torrent":
                self.reply(200, TORRENT)
            elif url.path == "/files/return.torrent":
                self.reply(302, Location="/gateway/1/download?link=opaque")
            elif url.path == "/files/invalid.torrent":
                self.reply(200, b"<html>Login</html>")
            else:
                self.invalid.append("unexpected static path")
                self.reply(404)
            return
        query = parse_qs(url.query)
        auth = query.pop("apikey", [])
        self.requests.append((url.path, query))
        if (
            self.server.server_port != 9696
            or auth != [KEY]
            or any(k.lower().replace("_", "") in ("apikey", "token") for k in query)
        ):
            self.invalid.append("bad origin or credential handling")
            self.reply(401)
            return
        method = query.get("t", [None])[0]
        if self.mode == "down":
            self.reply(503)
        elif method == "caps":
            caps = CAPS
            if self.mode == "disabled":
                caps = CAPS.replace('available="yes"', 'available="no"')
            if self.mode == "generic":
                caps = CAPS.replace(
                    '<tv-search available="yes"', '<tv-search available="no"'
                )
            if self.mode == "pages":
                caps = CAPS.replace('max="100"', 'max="2"')
            self.reply(200, caps.encode())
        elif self.mode == "auth":
            self.reply(401)
        elif self.mode == "slow":
            self.reply(429, **{"Retry-After": "1"})
        elif self.mode.startswith("xml"):
            code = self.mode[3:]
            body = f'<error code="{code}" description="{KEY}"/>'
            self.reply(200, body.encode(), **{"Retry-After": "1"})
        elif url.path == "/gateway/1/api" and method in ("tvsearch", "movie", "search"):
            self.search(query)
        elif url.path == "/gateway/1/download":
            self.download(query["link"][0])
        else:
            self.invalid.append("unexpected URL")
            self.reply(404)

    def search(self, query):
        def entry(name, new="S01E05"):
            return ITEM.replace("release-1", name).replace("S01E05", new)

        if self.mode == "pages":
            offset = int(query["offset"][0])
            metadata = f'<torznab:response offset="{offset}" total="5"/>'
            rows = metadata + "".join(
                entry(str(i)) for i in range(offset, min(offset + 2, 5))
            )
        elif self.mode in ("generic", "unrelated"):
            rows = (
                entry("other").replace("Example.Series", "Other.Series")
                + entry("prefix").replace("Example.Series", "Other.Example.Series")
                + entry("episode", "S01E06")
                + ITEM
            )
        elif "season" in query and "ep" not in query:
            rows = ITEM + entry("another", "S01E07") + entry("pack", "S01")
        else:
            rows = ITEM
        self.reply(200, GOLDEN.replace(ITEM, rows).encode())

    def download(self, link):
        if link == "opaque":
            self.reply(200, TORRENT)
        elif link == "oversize":
            self.reply(200, b"x" * 1025)
        elif link == "notpayload":
            self.reply(200, b"<html>Login</html>")
        elif link == "absent":
            self.reply(404)
        else:
            locations = {
                "file": "/files/release.torrent?aPiKey="
                + KEY
                + "&token=redacted#extra",
                "bounce": "/files/return.torrent",
                "invalid": "/files/invalid.torrent",
                "other": "/files/release.html",
                "moved": "/1/download?link=opaque",
                "local": "/gateway/1/download?apikey=" + KEY + "&link=opaque",
                "loop": "/gateway/1/download?link=loop",
                "foreign": "http://127.0.0.1:9797/should-never-be-contacted",
                "magnet": f"magnet:?xt=urn:btmh:{V2}&tr=http://example.invalid/{KEY}",
                "bad": "magnet:?xt=invalid",
            }
            self.reply(301, Location=locations[link])

    def reply(self, status, data=b"", **headers):
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        for k, value in headers.items():
            self.send_header(k, value)
        self.end_headers()
        self.wfile.write(data)


def rpc(method, payload=None, error=None):
    service = (
        "PluginService"
        if method in ("HealthCheck", "GetManifest", "ValidateConfig")
        else "IndexerPluginService"
    )
    conn = HTTPConnection("127.0.0.1", 8081, timeout=8)
    try:
        conn.request(
            "POST",
            f"/suyori.plugin.v1.{service}/{method}",
            json.dumps(payload or {}),
            {"Content-Type": "application/json", "Connect-Protocol-Version": "1"},
        )
        response = conn.getresponse()
        data = response.read()
        assert KEY.encode() not in data
        assert all(KEY not in value for _, value in response.getheaders())
        obj = json.loads(data)
        if error:
            assert obj["code"] == error, (method, obj.get("code"))
            if Handler.mode in ("slow", "xml500", "xml501"):
                assert response.status == 429
                assert response.getheader("Retry-After") == "1"
        else:
            assert response.status == 200, (method, response.status, obj.get("code"))
        return obj
    finally:
        conn.close()


def fetch(url, error=None):
    return rpc(
        "FetchReleasePayload", {"candidateId": "release", "payloadUri": url}, error
    )


def startup():
    for _ in range(50):
        try:
            manifest = rpc("GetManifest")["manifest"]
            break
        except ConnectionRefusedError:
            time.sleep(0.1)
    else:
        raise AssertionError("plugin did not start")
    assert manifest["id"] == "indexer_torznab"
    assert rpc("HealthCheck")["state"] == "HEALTH_STATE_HEALTHY"
    assert rpc("ValidateConfig")["valid"]
    caps = rpc("GetIndexerCapabilities")["capabilities"]
    assert caps["supportsSeasonPacks"] and caps["supportsEpisodeFilter"]
    assert caps["supportedIdProviders"] == ["tvdb", "tmdb", "imdb"]
    results = rpc("SearchByIds", {**SEARCH, "includeSeasonPacks": True})
    direct, pack = results["candidates"]
    assert direct["infoHash"] == HASH and pack["candidateId"] == "pack"
    assert direct["attributes"]["torznab.categories"] == "5040,105040"
    assert direct["seeders"] == 14 and direct["leechers"] == 2
    assert "apikey" not in json.dumps(results).lower()
    episode, season = [r[1] for r in Handler.requests[-2:]]
    for query in (episode, season):
        assert query["t"] == ["tvsearch"] and query["tvdbid"] == ["1234"]
        assert query["season"] == ["1"] and "q" not in query
    assert episode["ep"] == ["5"] and "ep" not in season
    payload = fetch(direct["payloadUri"])
    assert payload["contentType"] == "application/x-bittorrent"
    assert base64.b64decode(payload["payload"]) == TORRENT
    print("Manifest, config, health, caps, ID search, pack and torrent passed")


def search_cases():
    Handler.mode = "disabled"
    assert rpc("HealthCheck")["state"] == "HEALTH_STATE_UNHEALTHY"
    rpc("GetIndexerCapabilities", error="failed_precondition")
    before = len(Handler.requests)
    rpc("SearchByIds", SEARCH, "failed_precondition")
    assert len(Handler.requests) == before + 1
    rpc(
        "SearchByIds",
        {**SEARCH, "media": {**SEARCH["media"], "externalIds": []}},
        "invalid_argument",
    )
    assert len(Handler.requests) == before + 1
    Handler.mode = "unrelated"
    for provider in ("anidb", "anilist", "mal"):
        media = {
            **SEARCH["media"],
            "externalIds": [{"provider": provider, "value": "35"}],
        }
        request = {**SEARCH, "media": media}
        results = rpc("SearchByIds", request)
        assert [c["candidateId"] for c in results["candidates"]] == ["release-1"]
        query = Handler.requests[-1][1]
        assert query["q"] == ["Example Series"] and query["ep"] == ["5"]
        rpc("SearchByIds", {**request, "searchTitle": ""}, "failed_precondition")
        rpc(
            "SearchByIds",
            {**request, "media": {**media, "canonicalId": ""}},
            "invalid_argument",
        )
    Handler.mode = "generic"
    results = rpc("SearchByIds", SEARCH)
    assert [c["candidateId"] for c in results["candidates"]] == ["release-1"]
    query = Handler.requests[-1][1]
    assert query["t"] == ["search"] and query["q"] == ["Example Series S01E05"]
    assert not query.keys() & {"tvdbid", "ep", "season"}
    movie = {
        **SEARCH["media"],
        "domain": "MEDIA_DOMAIN_MOVIE",
        "externalIds": [{"provider": "imdb", "value": "tt0123456"}],
    }
    rpc("SearchByIds", {"media": movie})
    query = Handler.requests[-1][1]
    assert query["t"] == ["movie"] and query["imdbid"] == ["0123456"]
    Handler.mode = "pages"
    results = rpc("SearchByIds", SEARCH)
    assert len(results["candidates"]) == 5
    assert [r[1]["offset"] for r in Handler.requests[-3:]] == [["0"], ["2"], ["4"]]
    assert Handler.requests[-1][1]["limit"] == ["2"]
    Handler.mode = "ok"
    print(
        "Capability changes, narrow title fallback, movie ID, offsets and limits passed"
    )


def downloads():
    url = BASE + "/gateway/1/download?link="
    local = fetch(url + "local&ApiKey=redacted&token=redacted")
    assert local["contentType"] == "application/x-bittorrent"
    assert base64.b64decode(local["payload"]) == TORRENT
    for uri, urn in [
        (url + "magnet", "urn:btmh:" + V2),
        ("magnet:?xt=urn:btih:" + HASH + "&tr=redacted", "urn:btih:" + HASH),
    ]:
        response = fetch(uri)
        assert response["contentType"] == "text/uri-list"
        assert base64.b64decode(response["payload"]) == f"magnet:?xt={urn}\r\n".encode()
    static = fetch(url + "file")
    assert base64.b64decode(static["payload"]) == TORRENT
    for link, error in (
        ("bounce", "permission_denied"),
        ("invalid", "unavailable"),
        ("other", "permission_denied"),
        ("moved", "permission_denied"),
        ("foreign", "permission_denied"),
        ("bad", "permission_denied"),
        ("loop", "failed_precondition"),
        ("absent", "not_found"),
        ("oversize", "resource_exhausted"),
        ("notpayload", "unavailable"),
    ):
        fetch(url + link, error)
    print("Same-origin redirect, magnet, forbidden origin and payload limits passed")

    print(
        "Proxy prefix, credential-free files and redirect back to API blocked as expected"
    )


def failures():
    for mode, error in (
        ("auth", "unauthenticated"),
        ("xml100", "unauthenticated"),
        ("down", "unavailable"),
    ):
        Handler.mode = mode
        if mode == "down":
            assert rpc("HealthCheck")["state"] == "HEALTH_STATE_UNHEALTHY"
        before = len(Handler.requests)
        rpc("SearchByIds", SEARCH, error)
        assert len(Handler.requests) == before + (1 if mode == "down" else 2)
    for mode in ("slow", "xml500", "xml501"):
        Handler.mode = mode
        before = len(Handler.requests)
        if mode == "xml501":
            fetch("/gateway/1/download?link=opaque", "resource_exhausted")
        else:
            rpc("SearchByIds", SEARCH, "resource_exhausted")
        rpc("SearchByIds", SEARCH, "resource_exhausted")
        fetch("/gateway/1/download?link=opaque", "resource_exhausted")
        assert len(Handler.requests) == before + (1 if mode == "xml501" else 2)
        time.sleep(1.1)
    Handler.mode = "ok"
    assert rpc("HealthCheck")["state"] == "HEALTH_STATE_HEALTHY"
    assert rpc("SearchByIds", SEARCH)["candidates"][0]["infoHash"] == HASH
    print(
        "Authentication, outage, HTTP 429 and XML 500/501 Retry-After backoff and recovery passed"
    )


if __name__ == "__main__":
    for port in (9696, 9797):
        server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
    startup()
    if "--after-restart" in sys.argv:
        print("Service restart and secret reload passed")
    else:
        search_cases()
        downloads()
        failures()
    assert not Handler.invalid
