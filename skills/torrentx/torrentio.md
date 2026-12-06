# Torrentio: agent-selected discovery and streaming

Torrentio discovery already existed inside `ai_assistant.py`. It is now separate
from natural-language interpretation, release ranking and execution. The existing
Real-Debrid configuration remains supported. The same integration also accepts
Premiumize, AllDebrid, DebridLink, EasyDebrid, Offcloud and TorBox (plus Put.io and
HighWay) through Torrentio. These are Torrentio integrations, not seven new direct
provider clients. Stremio does not need to be installed.

The agent researches the work and episode identity, chooses sources and a release,
and explains the result. Torrentio metadata is a claim. It does not verify tracks,
bitrate, Remux provenance or overall quality. Read the appropriate domain guide.

## Local configuration

By default the bridge uses the user's `default_service` and its `api_key` from
`~/.gemini/config/debrid.json`. `realdebrid.json` remains a legacy fallback. With
no configured key, the public Torrentio endpoint returns P2P results; a paid cloud
service is not supplied for free.

For selected sources and other Torrentio settings, configure the official addon
at <https://torrentio.strem.fun/configure> and store its HTTPS manifest URL locally:

```json
{"manifest_url":"https://torrentio.strem.fun/providers=nyaasi,tokyotosho/manifest.json"}
```

Save this as `~/.gemini/config/torrentio.json` (or under `TORRENTX_CONFIG_DIR`).
This explicit manifest overrides the default debrid configuration. A manifest with
a debrid key sends that key to the Torrentio service, as Stremio does. Keep it out
of chat, logs and version control. Do not invent or replace the user's key.

Per-call `providers` can narrow enabled sources; it cannot widen an explicit
source allowlist in the manifest. Torrentio IDs differ from native source IDs.
Native `search.sources` continues to control direct torrent searches separately.

## Independent MCP calls

Pass `indexers:["torrentio","torrentsdb"]` to `torrentio_streams` for one
candidate list. Omit `indexers` for the original Torrentio behavior.
Two public listings collapse only if both the torrent hash and file index
match. `sources` preserves each matching indexer's cache claim and delivery
method. Distinct delivery methods can use separate stream IDs. Check the
top-level `indexers` statuses when a catalog is unavailable.

TorrentsDB uses its public catalog without debrid keys. Set
`verify_torbox_cache:true` for direct cache evidence on up to 80 distinct
returned hashes, if TorBox is configured. `torbox_cache.status` applies to
the torrent as a whole. `unknown` means lookup failed or configuration is
missing. `filters.cached_only` still filters addon claims before the limit.
The agent chooses the release and exact delivery method.

`torrentio_streams.filters` supports strict release conditions, sizes, languages,
`cached_only`, allowed `services` and `transports`. Conditions combine with AND;
one array contains OR alternatives. Filtering runs before `limit` or registering
stream IDs. Cache labels remain claims and rounded sizes remain intervals.
See the [complete filter reference](filters.md).

For a movie with a known title, use `filters.movie_identity` with `title`,
optional `aliases`, and `year` when known. The filter checks release names
before the display limit. A missing year is allowed. An explicit conflicting
year or an ambiguous title before the year keeps the result out of this strict
list. Review alternate names or search more broadly if the match is uncertain.
The agent still chooses the release.

1. `torrentio_streams`: `{ "media_type":"anime", "id":"kitsu:123:2", "providers":["nyaasi"] }`.
   This is a shape example, not a recommended title or verified identity. Movies
   use `tt123`; series use `tt123:season:episode`; anime can use Kitsu identifiers.
   Returns opaque `stream_id`, provider cache claims, exact P2P hash/file index
   where available, and `evidence_source: torrentio_claims`. It never opens a
   resolver link. Results are not automatically ranked or selected locally.
2. Inspect one chosen debrid result: `inspect_stream` with `stream_id`, optional
   `limits` and `selection`. Resolving requires `allow_provider_download:true`:
   even a claimed-cached result may start preparing a torrent in the provider
   account. Do not set this when the user prohibits adding/downloading at the
   provider. A missing flag returns `needs_provider_resolution` without resolving.
3. Play only if requested: `play` with `stream_id`, optional `player` and the same
   explicit resolution flag. Local files/HTTPS links still use `media` instead.
4. Download only if requested: `download` with
   `reference:{"kind":"torrentio_stream","id":"<stream_id>"}`, optional downloader
   settings and the explicit resolution flag. This uses the selected Torrentio
   service independently of the direct-magnet executor's selected provider.
   Acknowledgement is `submitted`, not completion. `execution_status` reads that
   job's result. Schedule `download_watch` separately when supported completion
   monitoring is needed; a submission acknowledgement alone is not completion.

Each action stands alone. Inspecting never plays a video or starts a local full
download. Downloading never searches subtitles or plays a video. A P2P result
returns `p2p_required`; use `torrent_files` and `inspect_torrent` with the exact
reference/files instead. The agent decides whether to use that fallback.

## Inspection and failure semantics

The native reader discovers a file's size with a one-byte range, then gives
ffprobe a local gateway. Default inspection is 60 seconds / 16 MiB, configurable
within existing limits. It requires exact uncompressed `206` responses and a
stable total length. Public HTTPS only; no userinfo, private IPs, redirects, or
proxies. DNS answers are filtered at connection time. HTTPS source URLs and addon
keys are not returned in MCP results. Opaque local stream records expire after
one hour; list streams again rather than guessing an ID.

`media.streams` contains the actual inspected tracks and measured/reported or
explicitly estimated quantities. Unknown track sizes/bitrates stay unknown.
Header inspection cannot prove that a release is the original disc or Studio
Master. `identity_evidence: torrentio_reference_not_content_hash` means the addon
identified that torrent; this is not a complete content hash verification.

Torrentio error/downloading placeholder videos are never passed to ffprobe or a
player as the requested media. `waiting_provider` means retry the selected stream
later, not a successful inspection. A stale cache label is possible, especially
for Real-Debrid. In the 2026-11-22 SSH test, Torrentio returned HTTP 403 both
without a key and with TorBox configured; no successful live Torrentio resolution
is claimed. The independent direct-provider path did inspect existing ready
TorBox files successfully. Other direct providers have fixture coverage, not
live account verification. Neither a cache label nor a successful cloud header
read guarantees a speed improvement over healthy torrent peers.

Official references: [configuration](https://torrentio.strem.fun/configure),
[stream handler](https://github.com/TheBeastLT/torrentio-scraper/blob/master/addon/addon.js),
[provider routing](https://github.com/TheBeastLT/torrentio-scraper/blob/master/addon/moch/moch.js),
[Real-Debrid cache limitations](https://github.com/TheBeastLT/torrentio-scraper/issues/305).

## Subtitle and episode hints

Stream results preserve `video_identity` (filename/exact reported size and optional
OpenSubtitles hash), `binge_group` and `sidecar_subtitles` when supplied. These
remain Torrentio claims. Sidecar language is inferred, absence of a list is not
proof of absence, and grouping never chooses a next episode automatically.
The agent can pass `stream_id` to `subtitle_search` without resolving it.
Read [subtitles.md](subtitles.md) for retrieving a sidecar by exact file index,
matching an external subtitle, or adjusting timing as an independent action.
