# MCP server

## TorrentX download card

The Windows bundle includes an MCP Apps card for user-requested download
status. Call `torrentx_dashboard` after `download` or `download_watch`.
Pass the execution report, its `job_id` for live updates, or both.
Search results and release comparisons use chat tables.

Use a version of the [Antigravity App that supports MCP Apps](https://antigravity.google/docs/mcp-apps).
The Windows bundle root is the plugin directory. Check its configuration with
`agy plugin validate --strict <bundle-path>`. The installed plugin server is
named `torrentx-dashboard_trx`.

The panel loads the Thmanyah Sans font locally from `Downloads/Thmanyah-Font-Family`.
Set `TORRENTX_DASHBOARD_FONT_DIR` to the family directory before starting MCP
if the font is elsewhere. The panel falls back to a system font.

Choose the work's `search.category` and a focused `search.sources` list, for
example `{"search":{"query":"Sousou no Frieren BD","category":"anime","sources":["nyaasi","animetosho_community_006"]}}`.
Expand the IDs explicitly when needed. Empty/omitted IDs use broader category
defaults: matching specialist scopes and general sites with that category filter.
Unclassified general sites are not added implicitly; explicit IDs remain exact.
`torrent_files` reads the file index, not the entire pack. Reuse its full catalog
with the next operation to select the exact episode without resolving it again.
Ordinary discovery and release recommendations start with `search`; video/audio
inspection is optional when requested or needed to verify a concrete condition.

For subtitle compatibility, `subtitle_tracks` lists Matroska subtitle headers
without FFprobe or AV packet probing. The agent chooses a dialogue reference,
then calls `prepare_subtitles` or independent tools. Comparison reports include
`source_identity`, `reference.sampled_cues` and `scope:sampled_timing_only`.
`candidate_cues` counts the candidate file, not the number of tested lines; the
score is a timing heuristic, not a guarantee. Never transfer the verdict to
another untested release.

After the agent selects external subtitle candidates, optional `prepare_subtitles`
downloads them and compares ready files against one explicitly chosen embedded
reference in one call. It preserves per-candidate failures and archive selections;
encoding repair requires `repair_encoding:true`. It never searches, chooses a
winner, shifts timing, downloads video or starts playback. Standalone operations
remain available. See [subtitle preparation](../skills/torrentx/subtitles.md).

Matroska inspection now attempts a bounded compact FFprobe input that skips font
payloads while preserving original stream metadata, IDs and sample packets.
Reports identify it with `probe_method:matroska_compact_headers`. Unsupported
layouts retain the direct probe within the same deadline and source byte budget.
Measure the complete request-to-ready workflow; cached comparison latency alone
does not measure cold torrent startup, subtitle discovery or downloads.

The original five research tools remain. Independent execution tools are now
`download`, `play`, `subtitle_search`, `subtitle_download`, `subtitle_sync` and
`execution_status`. `torrentio_streams` lists releases for an agent-selected IMDb
or Kitsu identity; `inspect_stream` probes one selected cloud stream. See
[Torrentio configuration and limits](../skills/torrentx/torrentio.md) and the
[execution contract](../skills/torrentx/execution.md). The agent owns research,
source/release selection and the final explanation.

On Windows, most MCP execution tools run in Rust. The bundled Python JSON
executor handles SSH downloads, their live status and MCP follow-up management.
Python also supports compatible search plugins. ffsubsync can also use Python if configured as a module. LAPSE, alass,
FFmpeg and rqbit run as external programs. `--python` selects an interpreter,
and `TORRENTX_SKILL_DIR` selects the skill directory. Torrentio works without a
Stremio installation and returns P2P results when no debrid account is configured.

[العربية](mcp.md)

`torrentx mcp` serves torrentx's operations as MCP tools over stdin/stdout. An agent calls them directly: no request files, no terminal commands. The server lives as long as its client, keeps sources loaded and one rqbit session warm, so re-inspecting a file resumes the partial download instead of starting over.

## Install

```powershell
torrentx setup
```

It detects the installed agents and lists them in a menu: arrows move, Space checks or unchecks an agent, Enter continues, Esc cancels. Then it asks whether to install the torrentx skill too. It shows every change and applies nothing until you approve. Each file is backed up before it is edited (`<file>.torrentx-backup-<time>`). Restart the agent afterwards.

| Agent | Id | What setup does |
| --- | --- | --- |
| Claude Code | `claude_code` | `claude mcp add --scope user torrentx -- <torrentx.exe> mcp` |
| Codex | `codex` | `codex mcp add torrentx -- <torrentx.exe> mcp` |
| Antigravity | `antigravity` | adds `torrentx` to `mcpServers` in `~/.gemini/config/mcp_config.json` |
| Claude Desktop | `claude_desktop` | `%APPDATA%\Claude\claude_desktop_config.json` |
| Gemini CLI | `gemini_cli` | `~/.gemini/settings.json` |
| Cursor | `cursor` | `~/.cursor/mcp.json` |

Claude Code and Codex are configured through their own CLIs, because each writes its configuration file while it runs. Without the `claude` CLI on PATH, setup edits `~/.claude.json` directly.

```powershell
torrentx setup --client antigravity,codex   # only these agents
torrentx setup --yes                        # do not ask: every agent found, with the skill
torrentx setup --no-skill                   # register the server only
torrentx setup --remove                     # remove the registration and the skill
```

The skill teaches the agent how to use torrentx: which tool to call, what to do on each failure, and what to research first for anime, films, series and music. Setup copies `skills\torrentx` from the bundle to `~/.claude/skills` (Claude Code), `~/.gemini/config/skills` (Antigravity), or the shared `~/.agents/skills` (Codex and the others). A `torrentx` skill folder setup did not write is left alone.

The registered path is the `torrentx.exe` setup ran from. Run setup again after moving the bundle.

### Manual registration

For any other MCP client, the command is the full path of `torrentx.exe` and the argument is `mcp`.

```json
{
  "mcpServers": {
    "torrentx": {
      "command": "C:\\Users\\<you>\\AppData\\Local\\torrentx\\torrentx.exe",
      "args": ["mcp"]
    }
  }
}
```

Codex (`~/.codex/config.toml`):

```toml
[mcp_servers.torrentx]
command = 'C:\Users\<you>\AppData\Local\torrentx\torrentx.exe'
args = ["mcp"]
```

## Tools

| Tool | Does |
| --- | --- |
| `find` | Search, inspect three files (first, middle, last episode) of each leading candidate, compare their actual streams, and check the file list for missing episodes. Start here. |
| `search` | Search and judge release names only; everything in it is claimed by names. |
| `torrent_files` | A torrent's files and their ids. |
| `inspect_torrent` | Inspect chosen files (`file_ids`) or a sample (`sample_files`). |
| `inspect_media` | Inspect a local media file. |
| `torrent_subtitle_download` | Retrieve one exact torrent sidecar, without video downloading or timing adjustment. |
| `compare_subtitles` | Compare 1–8 chosen local subtitle files against three samples from an explicitly selected embedded text track (local media, P2P catalog, or HTTPS). |
| `subtitle_extract` | Save one chosen embedded Matroska ASS/SSA/SubRip track through its index, without a video scan. Direct source/stream_index/output_path arguments; 30s/32MiB defaults, no overwrite or partial output. Reports index coverage separately from completeness; see the [subtitle guide](../skills/torrentx/subtitles.md). |
| `compare_stream_subtitles` | The same bounded timing comparison for one selected Torrentio stream; provider resolution requires `allow_provider_download`. |
| `subtitle_shift` | Apply an explicit constant offset to a new subtitle file without an external sync engine. |
| `subtitle_repair_encoding` | Undo an unambiguous UTF-8/Windows-1252 mix-up on a new copy, preserving cue times. |
| `provider_files` | Read an existing cloud transfer's files; agent chooses a file for direct `inspect_stream.provider_file` inspection without Torrentio or adding a transfer. |

Indexed Matroska timing comparison reads subtitle times/durations from its Cues index, skipping video/audio and attachments. The result reports `reference.evidence_source:matroska_subtitle_cue_index`; missing indexes or other containers retain the bounded packet path and may remain uncertain. Subtitle downloads warn about reversible mojibake but never convert automatically; repair is independent.

Timing comparison defaults to 12 seconds and 8 MiB total reference reads, with no full-video/audio fallback. Reference samples are reused for five minutes in the running server; cached comparisons read no source bytes. Verdicts distinguish compatible samples, constant offset, common time-scale drift, inconsistent samples and uncertainty. They do not certify every cue or translation quality. See [subtitle arguments and workflow](../skills/torrentx/subtitles.md).

Arguments are the fields of the [agent contract](agent-contract.md) without `operation` and `schema_version`, which the server adds. `search.category` defaults to `all` and `search.sources` to the sources suited to the category (adult, single-language, duplicate and retired sources run only when named), here and on the command line.

### Replies

By default the server returns a compact view: the first 20 search results (`max_results`), each with title, reference, size, seeders, eligibility, reasons for exclusion, and what the name claims under `claimed`. File lists separate video/audio `files` from `sidecar_subtitles` and their byte sizes (`max_files` per list, default 200). Empty values and container tags are dropped. A 20-result search is about 20 KB instead of 270 KB in full. `view: "full"` returns the complete agent response.

A compact `find` lists each candidate with its own evidence: `verified` holds the container and streams ffprobe read from its file, `unmet` the conditions that file did not meet. A candidate whose file was not read has no `verified` and no `position`, only `inspection_error`. `find` retries a candidate whose inspection hit `probe_timeout` once by itself, resuming the same partial download; such a candidate carries `attempts: 2`. `coverage` lists the episodes found in the torrent's file names, per season, with gaps and duplicates; with `analysis.target.episodes` set, `coverage.missing` names the requested episodes that have no file and `coverage.complete` says whether all are there, and such a candidate is placed after the complete ones. `consistency` shows how the other sampled files differ from the compared one (video, audio languages or codecs, subtitle languages).

`isError` is true for `error`, `failed` and `cancelled`. `partial` is not an error: the results are real and some are missing.

### What the agent reads on connecting

The server sends instructions that keep two kinds of facts apart:
- **Claimed:** everything in search results comes from release names and can be wrong.
- **Verified:** streams in a completed inspection come from the file itself.

A failed inspection (`probe_timeout`, for example) means nothing about that file's streams is known. The agent retries with a larger timeout (up to 120 s), and the server keeps what was downloaded. A `find` candidate that was not inspected gets no ranking position.
