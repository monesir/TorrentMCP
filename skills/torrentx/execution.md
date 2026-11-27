# Agent-owned research, explicit execution

The agent uses the original domain skills and native MCP/CLI tools for title
identity, source selection, search, inspection, release comparison, and the final
answer. This optional Python entry point executes an already selected action.
It contains no movie search, title parser, quality ranking, or report generator.

## Calling one operation

The existing local MCP server now exposes independent `download`, `play`,
`subtitle_search`, `subtitle_download`, `subtitle_repair_encoding`, `subtitle_shift`, `subtitle_sync`, and `execution_status`
tools. MCP supplies `schema_version` and `operation`; omit them from tool
arguments. Native `torrentx agent` keeps its original research operations.
The Python JSON CLI below remains available without MCP.

Optional Telegram/Discord adapters accept this same JSON contract. Their help
does not promise natural-language search or automatic release selection. Install
their separate dependencies in a virtual environment with
`python -m pip install -r requirements-bots.txt` beside the skill, then run
`run_all_bots.py` using that environment. `bot_config.json` follows
`TORRENTX_CONFIG_DIR` (default `~/.gemini/config`); an existing file beside the
bot scripts remains a read-only fallback until settings are saved to the profile.
Updating one bot's settings preserves the other bot's settings and the legacy
file. Callback tests use local fake messages; authenticating a real bot still
requires its own configured token.

For Torrentio results, [torrentio.md](torrentio.md) explains discovery,
inspection and selecting an opaque `stream_id` for playback/download. Existing
Real-Debrid configuration is retained; other configured services are routed
through Torrentio. Direct magnet execution below still supports Real-Debrid.

Requires Python 3 and the existing execution backend dependencies. Windows is the
current backend target. Locate `ai_assistant.py` beside the SKILL.md you loaded;
do not assume an Antigravity/Claude/Codex installation directory.

Write a UTF-8 JSON file with ordinary file-writing tools, then pass its path:

```powershell
$skillDir = 'C:\path\to\the\loaded\torrentx\skill'
python (Join-Path $skillDir 'ai_assistant.py') download --request 'C:\work\download.json'
python (Join-Path $skillDir 'ai_assistant.py') status --request 'C:\work\status.json'
```

`--request -` reads JSON from stdin until EOF. Limit: 16 MiB. JSON alone on stdin
also works without naming a subcommand. If both places name an operation, they
must agree. Natural-language positional commands are not executed. The optional
`--gui` window and existing bot adapters accept the same JSON contract; prose
returns `needs_agent_decision` without searching or downloading.

## Operations are independent

For episode follow-up, [monitoring.md](monitoring.md) describes the small local
tracking CLI: it prepares work for the agent and advances only from an existing
download's matching completed watcher. It performs no hidden release search or
automatic selection.

`provider_files` reads one existing cloud transfer using `service` and `transfer_id`.
TorBox also accepts an exact `info_hash_v1` instead of the transfer ID to match
its existing account library. A miss returns `not_in_library` and duplicates
return `needs_transfer_selection`; neither starts a cloud download. Seven
providers support explicit transfer IDs. Returned file IDs are strings.

After choosing a ready file, MCP `inspect_stream` accepts
`{"provider_file":{"service":"torbox","transfer_id":"7","file_id":"1"}}`
instead of `stream_id`. This bypasses Torrentio and uses the same bounded public
HTTPS reader. It generates a link for that existing file in memory, with no
magnet addition, change to cloud file selection, local download or playback.
Provider readiness and identity are checked again. Real-Debrid files must
already be selected; inspection never selects them. Keys and signed URLs are
omitted from public results. Account IDs and manifests do not prove the torrent's
content hash, disc provenance or perceptual quality.

The additional `storage`, `subtitle_deduplicate`, `media_mux` and `download_watch`
tools are documented in [postprocessing.md](postprocessing.md). They use the same
versioned JSON execution entry point; no natural-language intent parsing or
release selection is introduced. Mux outputs and synchronized subtitles are new
files, with originals preserved. Watchers require a separate explicit call after
download acknowledgement and report their own durable status.

Every request has `schema_version: 1` and exactly one `operation`:

| operation | Input fields | Effect |
| --- | --- | --- |
| download | reference; optional selection, download, filename | Submit only the selected reference/files to a downloader |
| play | exactly one of media or stream_id; optional player, subtitle_path **or** subtitle_paths, default_subtitle_path, title | Open the chosen media and activate the requested default subtitle |
| subtitle_search | query; optional imdb_id, season/episode, language, release_type, providers and one video identity source | Return candidates with release matching evidence |
| subtitle_download | subtitle, output_dir; optional basename, archive_member | Fetch one chosen external subtitle; multi-file ZIP needs selection |
| subtitle_sync | subtitle_path plus video_path or reference_subtitle_path; optional reference_stream, output_path, tool, timeout_seconds | Adjust timing against the chosen local reference, preserving originals |
| subtitle_shift | subtitle_path, offset_seconds; optional output_path | Apply only an explicit constant shift to a new copy, no external sync engine |
| subtitle_repair_encoding | subtitle_path; optional output_path | Reverse an unambiguous UTF-8/Windows-1252 mix-up on a new copy, preserving cue times |
| status | job_id | Read the saved operation state; refresh cloud preparation status if pending |

No operation implies another: `download` never searches, inspects, plays, downloads
a subtitle, or schedules synchronization. The agent can call the next operation
when needed. Playback with `subtitle_path` loads an existing subtitle only.

### Download an already selected direct link

```json
{
  "schema_version": 1,
  "operation": "download",
  "reference": {"kind": "https", "uri": "https://example.invalid/replace-with-selected-link"},
  "download": {"service": "none", "client": "aria2", "output_dir": "C:\\Downloads"},
  "filename": "selected-release.mkv"
}
```

`download.service` accepts `auto`, `none`, `realdebrid`, `alldebrid`,
`offcloud`, `torbox`, `premiumize`, `debridlink`, or `easydebrid`.
`auto` uses the user's configured service for magnets and skips cloud processing
for direct links. Put each key under `services.<service>.api_key` in the local
`debrid.json`; configuration follows `TORRENTX_CONFIG_DIR` when set.

To resume an existing provider transfer, supply
`reference:{kind:"provider_transfer",service:"torbox",id:"RETURNED_ID"}`.
The service is part of its identity: never move an ID between providers.
Legacy transfers without `service` remain Real-Debrid for compatibility.
`execution_status` refreshes the recorded provider only; it does not create a
transfer, choose files, request signed links, or submit a local download.

The executor supports one explicit action at a time. `waiting_provider` means
cloud preparation is still pending; call download again with the returned
provider identity when ready. `needs_selection` returns the exact file manifest.
`selection.paths` selects local output files; all cloud adapters except
Real-Debrid currently fetch the whole cloud torrent before local file selection.
EasyDebrid's documented API supports cached sources only: a cache miss returns
`cache_miss` with `asynchronous_transfer:false`, never invented progress. Its
transfer ID is a local opaque source identity. See
[provider contracts](../../docs/debrid-providers.md) for API references and limits.

`download.client` is `auto`, `aria2`, `qbittorrent`, `idm`, or `fdm`.
`auto` delegates a P2P magnet to qBittorrent, and a direct URL to the configured
downloader. Missing executables are a backend failure, never proof of download.

### Download to another Windows device

Call `download` once with the selected reference and `download.remote_host`.
Use the SSH alias, hostname or IP of the requested device, optionally with
`user@`, and set an absolute `download.output_dir` on that device. The host
must already accept non-interactive SSH from this computer and have a trusted
host key. Custom SSH ports and identities can be set in the user's SSH config.

For a magnet, remote delivery defaults to TorBox using the local key. An
existing TorBox transfer or a selected HTTPS link also works. TorrentX sends
only the selected HTTPS file links and destination over SSH. The remote worker
uses aria2 if available, then curl, then Windows PowerShell. Nothing needs to
be installed on that device. An existing destination file is preserved.

```json
{"reference":{"kind":"provider_transfer","service":"torbox","id":"TRANSFER_ID"},"download":{"remote_host":"my-media-pc","output_dir":"E:\\Movies"}}
```

Use `execution_status` with the returned `job_id` for remote bytes, total size
when known, measured speed, and completion. An uncached TorBox transfer returns
`waiting_provider` while a local worker waits up to 24 hours, then delivers the
same selected files to the remote host without adding the magnet again.
Transport interruptions are retried by the remote worker under the same job.
A strong HTTP ETag and a supported byte range allow partial reuse. Otherwise
the worker restarts the file safely. An existing destination is preserved.

### A selected magnet and exact files

```json
{
  "schema_version": 1,
  "operation": "download",
  "reference": {"kind": "magnet", "uri": "magnet:?xt=urn:btih:REPLACE_WITH_REAL_V1_HASH"},
  "selection": {"paths": ["Season 1/Episode 01.mkv"]},
  "download": {"service": "realdebrid", "client": "aria2"}
}
```

Use paths from a real catalog/manifest. Exact matching tolerates only a leading
`/`; it does not guess episodes from names or take the largest/first file.
`selection.all_media: true` explicitly selects every media file. For an entire
season, the agent must first establish that the pack covers the requested season,
then send its exact paths (or explicitly select the whole verified pack).

If a cloud torrent is awaiting file selection and several media files exist,
`needs_selection` returns the manifest. A single media file can be selected
without an extra choice. A desktop P2P adapter cannot enforce per-file choices:
it returns `needs_selection` without submitting a download when `paths` is used;
whole-torrent delegation requires explicit `all_media: true`.

For a pending cloud transfer, keep `job_id` and query `status`. Once the provider
is ready, resume that same transfer (do not re-add the magnet):

```json
{
  "schema_version": 1,
  "operation": "download",
  "reference": {"kind": "provider_transfer", "id": "RETURNED_TRANSFER_ID"},
  "selection": {"paths": ["Season 1/Episode 01.mkv"]},
  "download": {"client": "aria2"}
}
```

### Other individual calls

```json
{"schema_version":1,"operation":"play","media":"C:\\Downloads\\selected-release.mkv","player":"mpv"}
```

Multiple selected subtitles can be sent in one `play` call, without searching,
changing their text/encoding, synchronizing them, or starting a downloader:

```json
{"schema_version":1,"operation":"play","stream_id":"EXACT_SELECTED_STREAM_ID","player":"mpv","subtitle_paths":["D:\\Subs\\chosen.en.srt","D:\\Subs\\chosen.ar.ass"],"default_subtitle_path":"D:\\Subs\\chosen.ar.ass","title":"Chosen release"}
```

`subtitle_paths` accepts at most eight existing local subtitle files; it cannot
be combined with `subtitle_path`. Exact duplicate paths are removed while their
order is preserved. Set `default_subtitle_path` to the user-requested subtitle;
it must belong to that supplied list. If omitted, the first supplied subtitle
(or the single `subtitle_path`) is the default. The agent chooses the exact file;
the tool does not infer the user's preference from language labels or filenames.
`title` labels MPC-HC's playlist entry or MPV's window.
No directory scan, automatic subtitle choice, RTL rewriting
or conversion occurs. MPC-HC uses a UTF-8 playlist containing all selected paths
and its process API to select/confirm the default. Ambiguous or unconfirmed
MPC labels never trigger a guessed track or a global preference change. If MPC
cannot confirm selection, its newly launched instance is stopped and MPV is
used when installed, with `player_fallback_from` and `player_fallback_reason` in
the receipt. Without a compatible fallback the request fails explicitly.
MPV uses repeated subtitle arguments and a small per-launch script that selects
the exact external filename after loading. It selects once, so a later manual
subtitle change stays in effect. VLC and PotPlayer receive a single explicit
subtitle; a multi-subtitle request may fall back to another
installed compatible player, reported as `player_fallback_from`. No files are
silently omitted. Player installation remains a separate explicit action.

`submitted` and `submitted_subtitle_paths` describe the launch command, not
confirmed playback or loaded tracks. The result includes `process_id`, the
actual player, `default_subtitle_path`, `default_subtitle_confirmed` and
`playback_confirmed:false`; a start failure is never reported
as successful playback. Signed media URLs and full command lines are omitted
from execution receipts. MPC-HC's selected playlist is retained under the private
config directory's `torrentx-playback` folder; existing playlists and media are
never replaced. Playback does not edit global player settings or the registry.

Optional `playback.json` in the normal config directory maps custom portable
player executables, for example `{"player_paths":{"mpv":"D:/Tools/mpv/mpv.exe"}}`.
Values are existing absolute executable paths, not shell commands.

`default_subtitle_confirmed:true` is returned only after a positive native
selection acknowledgement (currently MPC-HC). For MPV the launch script performs
selection after media loading; a launch receipt alone does not assert that its
asynchronous selection has completed. Global preferred-language settings and
the original subtitle files remain untouched.

Prior art: 9jfcc/TorrentX `417deef6411900c36b15a564038353f8377e097c` integrates
multiple subtitles into player commands/playlists. These adapters use the
documented MPV, MPC-HC and VLC interfaces while retaining agent-owned selection
and preserving subtitle bytes. Its search/selection pipeline, player-setting
edits, automatic text rewrites and unused stream-proxy path are not adopted.

```json
{"schema_version":1,"operation":"subtitle_search","query":"Exact release name","imdb_id":"tt1234567","language":"ar"}
```

Pass one selected record from `ranked_subtitles` as `subtitle` to
`subtitle_download`; supply an output directory and optional basename.

```json
{"schema_version":1,"operation":"subtitle_sync","video_path":"C:\\Downloads\\selected-release.mkv","subtitle_path":"C:\\Downloads\\selected-release.ar.srt"}
```

```json
{"schema_version":1,"operation":"status","job_id":"RETURNED_32_HEX_JOB_ID"}
```

## Results and limits

One JSON response goes to stdout; backend diagnostics go to stderr. Unknown fields
and contradictory operation names fail before calling a backend. Exit codes:
`0` for a handled result, `1` for failed, `3` for partial. A zero exit code can
mean `needs_selection` or `waiting_provider`; inspect `state`.

`submitted` means the existing downloader backend acknowledged the request.
It **never** means completed. These submissions report `completion_confirmed:
false` and `monitoring: submission_only`. `status` preserves that uncertainty;
full downloader progress/completion tracking is deferred. Cloud `provider_ready`
means ready on the provider, not downloaded onto the user's PC.

The executor saves result records under `~/.gemini/config/torrentx-execution`
(`TORRENTX_CONFIG_DIR` can override this root). Records contain neither source
URLs nor API keys. No service is published. Bot ownership and the WMI launch
mechanism are unchanged by this policy change.

Native `torrent_subtitle_download` retrieves a chosen torrent sidecar through
rqbit; it is available via MCP or `torrentx agent`, rather than the Python executor.
Read [subtitles.md](subtitles.md) for exact fields, identity evidence, archive
selection, optional engine dependencies and timing verification limits.

Native `compare_subtitles` and MCP `compare_stream_subtitles` compare chosen local
candidates to bounded embedded-reference samples (default 12 seconds/8 MiB).
They never download candidates or alter files. A confirmed sampled constant offset
can be applied separately with `subtitle_shift`; do not apply it to drift or an
uncertain/inconsistent result. All matching details and limits are in the same guide.
