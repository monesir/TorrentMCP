---
name: torrentx
description: Find torrents and verify what is really inside them with torrentx. Use when the user asks for a movie, series, anime or other release, asks which release is best, or wants to know a torrent file's real resolution, codecs, audio or subtitle tracks.
---

# TorrentX

Use the connected MCP tools directly. You choose the sources, release, exact file and subtitles. Submit downloads or start playback only when the user asks.

## Find and choose

1. Start with one `search` for a known title and year. Pass the requested `category`, a focused list from the user's enabled sources, and known `analysis.target` fields. Anime usually starts with `nyaasi` and `animetosho_community_006`. Films usually start with `thepiratebay` and `torrentdownload`. Expand if the coverage or results justify it. Use `media_identity` or the field guide when the title, season or episode numbering is ambiguous.
2. Put exact requirements in `analysis.filters`, for example `formats:["remux"]`, `release_sources:["bluray"]`, and `resolutions:[2160]`. `analysis.constraints` retains nonmatches for comparison. Use the compact default when choosing a release and preferences to rank eligible candidates. Read [filters.md](filters.md) for detailed fields. A request for one episode may be filled by a season pack. Search the season for Blu-ray packs and select the exact episode inside.
3. Search uses saved cache preferences on the MCP host. For an explicit cache request, pass `cache:{"service":"torbox","mode":"only"}`, or `prefer`/`off` as requested. Search queries TorBox directly. If a candidate lacks cache evidence and it matters, use one `torbox_cache` call for the references. In `only` mode show confirmed hits and report if cache could not be verified. Use `provider_library` for the user's own transfers. Default to quality unless the current request or `preferences.rank_by` sets another priority.
4. Compare the results. Release names support claims about source or quality. A real inspection supports actual stream specs. A Remux can preserve the disc streams without re-encoding, and FFprobe alone cannot decide visual quality. Use file IDs and hashes internally. Include hashes in chat only if requested.

## Take the shortest useful path

- For search alone, return candidates or a recommendation from the available evidence. Use `torrent_files` when the exact pack contents matter. Pass `episode_filter:{"season":2,"episode":3}` for a named episode. Use the original file IDs. For actual stream details, pass the same filter to `inspect_torrent` and let it verify a unique filename match in one call. If it returns `episode_selection_required`, resolve the filename ambiguity yourself before choosing an ID. Use `find` only for an inspected comparison.
- For a single target episode from an existing TorBox transfer, pass `owned_episode_files:true` on the initial search. Choose the release and exact path from its `owned_episode_files.files`, then pass its `reference` and the path in `download.selection.paths` if the user asked to download. Filename evidence identifies candidates. Use `provider_files` when the chosen release lacks usable file evidence. The separate `cache` field is evidence of shared TorBox cache.
- Group up to 12 independent checks with `read_batch`. With slow progressive searches, use a bounded `wait_ms` on `search_start` or `search_status` and keep the returned `job_id`. For intermediate results, pass the last `revision` as `after_revision`. Pending sources may change rankings. Use `request_state` to resume a saved choice when needed.
- Start subtitle work after choosing the release, during an authorized download or when preparing playback. Use `subtitle_tracks` for embedded tracks, `subtitle_search` with `view:"compact"` for external candidates, and `prepare_subtitles` or a comparison against a chosen full-dialogue track for timing evidence. If samples are uncertain or show drift, use the full reference as described in [subtitles.md](subtitles.md). Report unverified timing as such.
- For explicit delivery, use [execute-selected.md](execute-selected.md). For SSH downloads set `download.remote_host` and the destination's absolute `download.output_dir`. For one exact local P2P file, reuse the resolved torrent reference, hash and chosen file ID as a `torrent_file` download reference. Use the returned job ID to check completion and the confirmed target path for follow-up work. If work must resume later, use a host-provided timer when available, as described in the execution guide. Use the MCP chat card only for an acknowledged download or watcher.

## Present choices

For multiple releases, use **الخيار | اسم الملف | المواصفات | الحجم | رأيي**. Use the actual filename when known. Label specs **الصورة**، **الصوت**، **الترجمة** when supported, and put brief advice in **رأيي**. Use only decimal GB. Write **سيدرز** for reported counts and omit counts below 10 when the release is confirmed cached. State TorBox cache clearly. After hard requirements, group confirmed hits first when cache is preferred and order each group by the user's priority. State significant source failures, limits and unknowns briefly.

## Guides by task

- Release conventions and source alternatives: [anime](anime.md), [films](movies.md), [series](series.md), [music](music.md), [books and audiobooks](books.md), [games](games.md).
- Request fields, saved preferences, paged search, provider file inspection, and failure handling: [release workflow](release-workflow.md). Use [Torrentio](torrentio.md) when the user chooses that route.
- Extraction, text review and synchronization: [subtitles](subtitles.md). Watchers, mux and storage: [postprocessing](postprocessing.md). Season gaps and follow-ups: [monitoring](monitoring.md).
- Without MCP, send JSON with `schema_version:1` and `operation` on stdin to `torrentx agent`. Keep one `torrentx serve` process for repeated requests. The [execution guide](execute-selected.md) covers the standalone execution fallback.
