# Subtitle files, release matching and timing

The agent chooses the subtitle and reference. Searching, fetching, adjusting
timing and playback are independent actions. A shared release name, cached video
or successful timing-engine exit does not prove synchronization or text quality.

For a subtitle timing request, the light path is: one chosen video/file ID,
`subtitle_tracks`, one caller-selected full-dialogue text reference, then
`prepare_subtitles` with the external records you chose. This reads track headers
and short timing samples; a general video/audio inspection is optional. Subtitle
search can overlap file listing/track discovery once the exact episode is known.

`subtitle_tracks` takes `{"source":{"kind":"media","input":{"kind":"local_file","path":"C:\\Downloads\\episode.mkv"}}}`
or `source:{kind:"torrent",torrent:<full catalog>,file_id:<exact ID>}`. It lists
subtitle indices, codec IDs, language/title tags and dispositions from bounded
Matroska headers, including image-based tracks marked unsupported for sample
comparison. It selects nothing. Defaults: 12 seconds and 2 MiB. Unsupported
containers remain explicit; use general inspection only when needed. The CLI
adds `schema_version:1,operation:"subtitle_tracks",tracks:{source:...}`.

Preferred short P2P source for `subtitle_tracks`, `compare_subtitles`,
`prepare_subtitles` and `subtitle_extract`:
`{"kind":"torrent_file","reference":EXACT_SEARCH_RESULT_REFERENCE,"file_id":0}`.
Use the exact file ID from `torrent_files`; no full catalog copying is needed.
The existing `kind:torrent` full-catalog input remains supported for callers
that bind their prior file list. Both paths verify torrent identity and select
one exact video. Subtitle operations disable speculative head/tail warm-up;
rqbit still downloads whole pieces and its P2P traffic is not the range budget.
Metadata-only MCP `torrent_files` defaults to 15 seconds. Raise the explicit
limit only when waiting longer for the chosen swarm is justified.

## Locate what exists

### Save an embedded track

Use `subtitle_extract` only when the caller wants an embedded subtitle saved as a
file. MCP arguments are direct, as with `subtitle_tracks`:

```json
{"source":{"kind":"media","input":{"kind":"local_file","path":"C:\\Downloads\\episode.mkv"}},"stream_index":3,"output_path":"C:\\Downloads\\episode.ar.ass","limits":{"timeout_seconds":30,"max_read_bytes":33554432}}
```

For P2P use `source:{kind:"torrent",torrent:<full catalog>,file_id:<exact ID>}`;
HTTPS inputs use the existing `MediaInput`. CLI wraps these fields in
`extraction` with `schema_version:1,operation:"subtitle_extract"`. Select the
global subtitle index returned by `subtitle_tracks`, never the first track by
default. Preserve its codec extension (SubRip `.srt`, ASS `.ass`, SSA `.ssa`).
If the user explicitly asks to save an embedded language and the output format
is known, pass `tagged_language:"ar"` (or the requested two-letter code) in place
of `stream_index`. A unique eligible header tag can be extracted in the same
call. Ambiguous, limited, unsupported or untagged results return track choices
without writing a file. Use a specific index after reviewing those choices.
Container tags give language evidence and leave dialogue coverage unverified.
No FFmpeg installation is needed. The output is a new file in an existing
directory; existing files are never overwritten. Defaults: 30 seconds, 32 MiB
of range reads, at most 10,000 cues and 8 MiB of text. Failure, cancellation,
unsupported image/WebVTT/encrypted/compressed tracks, or missing/inconsistent
indexes produce no partial file and no whole-video fallback.

Extraction reads every indexed block of the chosen text track, preserving ASS
styles/text and container timing. `coverage:all_indexed_packets` describes what
was read. Packet-count tags, when available, must match; otherwise extraction
fails. `complete_track_verified:false` remains explicit: neither a Cues index
nor container count tags prove that no subtitle was omitted by the muxer. This
is not the short-window timing sample or proof of translation quality. Fonts
are not extracted. P2P may download neighboring bytes in whole torrent pieces;
the read budget measures requested ranges, not total network traffic.

Inspection pieces are temporary: standalone CLI services delete their owned
session at shutdown. MCP parks closed torrents for warm retries (up to eight,
2 GiB of reported downloaded data, ten minutes), then its 30-second reaper
evicts them. Closing MCP deletes the session; the next start removes unlocked
crashed sessions. Saved subtitle files and normal user downloads are separate.

- `inspect_stream` / `inspect_torrent` return embedded subtitle streams from the
  video: codec, language/title tags and dispositions when present. Tags do not
  prove the actual language, dialogue accuracy, timing or translation quality.
- `torrentio_streams.sidecar_subtitles` lists supported external files Torrentio
  reports inside that torrent: SRT, ASS, SSA, VTT, exact reference and file index.
  `language_evidence: torrentio_filename_inference` is a guess, not a text check.
  `sidecar_subtitles_status: not_reported` does not mean absent; cloud results can
  omit the list. Use `torrent_files` to get the actual catalog when needed.
- Compact `torrent_files` includes `sidecar_subtitles` and their byte sizes,
  separately from video/audio `files`. An omitted list/count limit is explicit.
- Torrentio's localhost:11470 links describe Stremio's streaming server. Our
  adapter translates same-torrent links into file references; it never contacts
  that port. Stremio installation is not required.

Download the exact chosen sidecar with native MCP `torrent_subtitle_download`:

```json
{"subtitle":{"reference":{"kind":"magnet","uri":"magnet:?xt=urn:btih:REPLACE_WITH_REAL_HASH"},"file_id":4,"output_path":"C:\\Downloads\\chosen.ar.ass","limits":{"timeout_seconds":60}}}
```

Use the actual hash and file ID from discovery/catalog, never those placeholders.
The native JSON CLI uses `schema_version:1`, `operation:"torrent_subtitle_download"`
and the same `subtitle` object. Metadata is rechecked, the chosen file must be a
nonempty text subtitle <=8 MiB, and its extension must be preserved. The target
must be new in an existing directory. Only this file is requested; BitTorrent
pieces can overlap neighboring files. It still needs reachable peers; a cached
video does not establish cloud availability of its sidecar.

## Find a matching external subtitle

### Short path after the agent has chosen candidates

MCP `prepare_subtitles` downloads 1..8 explicitly selected provider records,
optionally repairs diagnosed reversible encoding with `repair_encoding:true`,
then compares all ready candidates against one explicit full-dialogue
`stream_index`. Supply `source` as in `compare_subtitles`, an existing absolute
`output_dir`, and `candidates:[{"id":"arabic-bd","subtitle":EXACT_PROVIDER_RECORD}]`.

The total `timeout_seconds` defaults to 60 (maximum 180), with at most two
parallel downloads. Comparison `limits` default to 12 seconds/8 MiB. Results keep
input order, IDs, paths, per-stage failures and ZIP `archive_members`. Choose an
exact archive member on a subsequent call; an episode is never silently selected.
Successful files remain after partial failure. Existing filenames are refused.

`completed` means preparation/comparison ran; read individual timing verdicts.
The agent still chooses. No search, quality ranking, winner selection, timing
shift, video download or playback occurs. Independent operations remain available.
If this tool is absent from the client tool list, it is connected to an older build.

`subtitle_search` accepts an exact IMDb identity and, for series, both `season`
and `episode`. A season can be 0 for specials. Choose `providers` explicitly when
needed: `stremio_opensubtitles`, `subdl`, `subsource`, `subscene`. API-key sources
read `subtitles.json` under the normal local configuration root.

Supply at most one additional identity source:

- `stream_id`: reuse Torrentio's filename, exact reported size and optional hash,
  without resolving the URL or starting cloud preparation. Evidence stays claimed.
  The requested IMDb/episode identity must agree with the selected stream.
- `video_path`: compute identity from a local video, reading only its first and
  last 64 KiB plus its byte length. Files <128 KiB have no calculated hash.
- `video_identity`: explicit `filename`, `size_bytes`, `opensubtitles_hash` when
  already available. Values supplied by the caller remain claims.

```json
{"query":"Exact release name","imdb_id":"tt1234567","season":1,"episode":2,"language":"ar","stream_id":"RETURNED_STREAM_ID","providers":["stremio_opensubtitles","subdl"]}
```

OpenSubtitles uses a 16-hex-character video hash, not the 40-character torrent
infohash. The official Stremio OpenSubtitles addon receives filename/hash/size;
SubDL supports filename plus exact season/episode filters. Legacy SubScene and
SubSource paths do not implement exact episode/non-Arabic search and say so.
SubDL needs the user's key; other source outages are reported independently.

`match_evidence.hash_match` is `provider_reported` only when the response confirms
a match; sending a hash alone leaves it `unknown`. `timing_status` is still
`unknown`. `subtitles` contains candidates in provider order, without translator
bonuses or a hidden best-choice rule. `ranked_subtitles` is a compatibility alias
for that same list, not a synchronization ranking. Source-type labels are name
claims, never verification. The agent assesses edition, release, language, FPS,
hearing-impaired/signs-only/full-dialogue needs from available evidence.
`match_evidence.release_platform_claims` lists recognizable service labels
next to WEB-DL or WEBRip in reported release names. Treat them as release
matching clues; they do not establish authorship, translation quality, or timing.

`subtitle_download` fetches the chosen external record, preserving raw bytes and
SRT/ASS/SSA/VTT format. A ZIP with multiple subtitles returns `needs_selection`
and `archive_members`; choose one exact `archive_member` on the next call. It
never takes the first episode or converts styled ASS to SRT. Existing targets
are refused. Downloading never adjusts timing or starts playback.

Downloads diagnose a reversible UTF-8/Windows-1252 mix-up without changing bytes.
`encoding_status:suspected_mojibake` is a warning, not proof of readable Arabic.
Call independent `subtitle_repair_encoding` only when a corrected copy is wanted:

```json
{"subtitle_path":"C:\\Downloads\\chosen.ar.srt","output_path":"C:\\Downloads\\chosen.ar.encoding-fixed.srt"}
```

This strictly reverses that mix-up without replacing/discarding characters,
including CP1252's undefined byte controls seen in upstream subtitle responses.
It preserves the original and creates a new file (default `.encoding-fixed`),
retaining formatting, BOM/encoding, line endings and every cue time. Ambiguous,
mixed or already readable text, overwrites and changed cue times are refused.
The result verifies encoding repair, not translation quality or synchronization.

## Adjust timing when needed

### Fast comparison against the embedded reference

Use native `compare_subtitles` after downloading 1..8 candidates the agent chose.
It reads timing samples of the chosen embedded **text** subtitle, not its full text,
and compares all candidates to the same samples. It never searches/downloads a
candidate or selects a winner. ASS/SSA, SRT, VTT and mov_text references are
supported; bitmap PGS/VobSub and hardsubs are not converted/OCRed in this path.

For indexed Matroska/WebM, the fast path reads `SeekHead`, `Info`, `Tracks` and
the selected subtitle's `CueTime`/`CueDuration` entries. It skips attachments and
video/audio payloads. `reference.evidence_source:matroska_subtitle_cue_index`
identifies this container-index evidence; it does not extract dialogue or verify
every block against the index. Track numbers are mapped to the exact global stream
index. Missing subtitle duration/index, unsupported timing transforms or other
containers retain the bounded FFprobe packet path (`ffprobe_packet_timing`). Those
files can still exceed the budget; limits are never raised automatically.

```json
{"comparison":{"source":{"kind":"media","input":{"kind":"local_file","path":"C:\\Downloads\\episode.mkv"}},"stream_index":2,"candidates":[{"id":"arabic-a","path":"C:\\Downloads\\a.ar.ass"},{"id":"arabic-b","path":"C:\\Downloads\\b.ar.srt"}]}}
```

`stream_index` is the **global stream index** returned by `subtitle_tracks` or
inspection; it is not the Matroska TrackNumber. Choose a
full-dialogue track, not signs-only, forced captions, commentary or karaoke.
The native JSON CLI adds `schema_version:1`, `operation:"compare_subtitles"`.
`source.kind:"media"` also accepts the existing bounded `remote_https` and local
`download_service` MediaInput. `source.kind:"torrent"` instead takes the complete
`torrent` catalog (`torrent_files` with `view:"full"`) plus the exact video
`file_id`; it verifies that catalog before opening the P2P file.

For an existing ready cloud file, use `compare_stream_subtitles` with
`provider_file:{service,transfer_id,file_id}` from `provider_files`, the exact
embedded `stream_index`, and local `candidates`. For Torrentio, use its opaque
`stream_id` in place of `provider_file`. Torrentio resolution requires
`allow_provider_download:true`; cache claims alone never authorize resolving.
If the selected external candidates still need downloading, give the same
`provider_file` to `prepare_subtitles` in place of `source`. It saves the
selected subtitles and compares the readable ones against that exact cloud file.
When the user specifies the reference language, `tagged_language:"en"`
can replace `stream_index` in comparison or `prepare_subtitles`. It uses a unique
eligible Matroska subtitle tag. For multiple matches or an unsupported
track, use the returned choices to supply an exact stream index.
The tool reads the selected candidates before requesting provider resolution.
When none can be read, fix the reported candidate error before retrying. The
same time budget covers candidate parsing, resolution and sampling. P2P
Torrentio results use the catalog route.

Speed defaults: 12 seconds, 8 MiB of charged source reads for the **whole call**,
and three 30-second windows spread over the episode (shortened for short videos).
`limits.timeout_seconds` and `limits.max_read_bytes` can explicitly raise/lower
the existing native bounds; `window_seconds` is 10..60 and `max_offset_seconds`
1..120 (default 30). FFprobe uses a small header probe. If this cannot identify
the track, duration or sufficient cues, the result stays uncertain. There is no
automatic full-video extraction, audio decode, Whisper call or slow fallback.
P2P metadata/pieces still depend on peers; charged range bytes are not a measure
of all BitTorrent protocol traffic or overlapping/prefetched pieces.

All candidates share one reference read. Up to 16 sampled references are kept in
the running process for five minutes. A repeat comparison can return
`reference.cache_hit:true`, with zero source bytes/requests. `refresh_reference`
explicitly rereads it. Local cache keys include resolved path, size and modified
time; cloud keys use the chosen source reference, not a whole-file content hash.
Restarting a standalone CLI process clears the cache; MCP/daemon reuse preserves it.

Returned `candidates` stay in request order. Each has evidence for its windows:
onset matches, timing-overlap score, competing-offset margin and estimated offset.
The score is a heuristic, not a probability. Verdicts:

- `compatible_samples`: sufficiently distinctive sampled timings already align.
- `constant_offset`: the same shift aligns at least two dense windows and every
  requested window supports it, including sparse windows; `suggested_offset_seconds` uses
  **reference time minus candidate time**.
- `drift_detected`: a common time-scale ratio fits better; a constant shift is
  not offered. This does not establish the video's actual frame rate or cause.
- `inconsistent_samples`: offsets disagree across windows; edits may differ.
- `uncertain`: sparse, periodic/ambiguous, unreadable, out-of-range or unavailable
  reference/candidate. Read failures/deadlines never become positive verdicts.

Missing, ambiguous or contradictory windows must not be ignored just because two
other windows agree. `requires_full_reference:true` and
`recommended_action:extract_reference_then_sync` route a requested synchronization
to the already selected track: call `subtitle_extract` with a new matching
ASS/SSA/SRT output, then `subtitle_sync` with that saved
`reference_subtitle_path`, the chosen candidate and a new output. Omit `tool` to
use a strict uniform-FPS check against the full supplied reference, then LAPSE
and alass on failure/uncertainty when that shortcut is unsuitable. A drift verdict also takes this
route; `subtitle_shift` cannot fix it. If extraction or synchronization fails,
preserve the candidate and report unverified timing instead of retrying a guessed
shift or silently downloading/scanning the video. For compatibility-only requests,
report the uncertainty; comparison itself remains read-only.

For `reference_timeout`, follow `retry_guidance`: do not repeat an identical
request. At most one justified attempt with a larger deadline is appropriate per
source/file/stream; after that, report unverified timing and retain the downloaded
candidate. A new output filename is not a new reference, and increasing a byte
budget that was not reached does not fix a timeout. Another attempt needs changed
source/reference availability or an explicit user request to keep waiting.

These verdicts cover timing samples only. They do not verify translation text,
actual language, every cue, or an entire edition. The agent combines them with
release/episode identity and chooses; absence of sufficient evidence is explicit.
Keep the exact `source_identity` (torrent hash/file ID or local path) with the
verdict. `candidate_cues:269` can accompany `reference.sampled_cues:18`: only the
samples were tested. A score such as 0.93 is not "93% of the dialogue verified",
and a verdict against EMBER is not evidence for a different Beatrice release.

For a supported **constant** offset, the separate `subtitle_shift` operation is
fast and needs no alass/ffsubsync:

```json
{"subtitle_path":"C:\\Downloads\\chosen.ar.ass","offset_seconds":-7.3,"output_path":"C:\\Downloads\\chosen.ar.shifted.ass"}
```

This applies only the agent's exact finite offset (-3600..3600 seconds), creates
a new file, preserves original bytes apart from timestamps (including ASS styles,
text, encoding and line endings), and refuses overwrite or negative resulting
timestamps. Default output is `<name>.shifted.<extension>`. It does not fix drift
or cuts. `timing_status:adjusted_unverified` remains explicit; compare the shifted
candidate with the cached reference to check the same timing samples again.

### Other synchronization engines

`subtitle_sync` accepts `subtitle_path` plus exactly one reference:

- `reference_subtitle_path`: a local subtitle known to be synchronized to this
  exact video edition. Its language can differ; engines compare speech timings.
  A selected Blu-ray PGS `.sup` file is also supported as a timing-only reference.
  Pass an already extracted SUP from the same release. The engine uses complete
  display intervals, and the receipt reports `pgs_visibility_timing_only`.
- `video_path`: local video. ffsubsync defaults explicitly to audio `a:0`.
  `reference_stream:"a:1"` chooses the second audio, or `"s:0"` uses the first
  embedded subtitle directly. These are zero-based **within kind**, not global
  ffprobe stream indexes. Choosing a reference stream uses ffsubsync, never alass.
- For a local embedded PGS reference, send `video_path` and
  `reference_pgs_stream_index` with the exact **global** index from inspection.
  The tool verifies the codec, copies the selected subtitle track into private
  temporary files, and synchronizes the chosen text subtitle against its timings.
  Do not also send `reference_stream`. This reads the local video container and
  returns `pgs_visibility_timing_only` as the reference evidence.

```json
{"video_path":"C:\\Downloads\\chosen.mkv","reference_stream":"s:0","subtitle_path":"C:\\Downloads\\chosen.ar.ass","output_path":"C:\\Downloads\\chosen.ar.synced.ass","tool":"ffsubsync","timeout_seconds":540}
```

`tool` is `auto`, `lapse`, `alass`, `ffsubsync` or `autosubsync`. With an explicit
subtitle reference, `auto` can finish a uniform FPS correction directly only when
all ordered cue starts AND ends agree with a common frame-rate ratio within
2 ms, the serialized output passes the same check, and the reference is distinctive.
It reports `tool:torrentx_verified_affine` and preserves text, styling, encoding
and originals. With one offset jump it can report `tool:torrentx_verified_two_segment`
and both segment offsets. Both segments must have enough cues, share one supported
rate, and match every serialized start and end against the complete supplied
reference within 2 ms. Different counts, overlapping cues at the jump, multiple
jumps, ambiguous references or excessive residuals keep the LAPSE -> alass path.
Explicit engine choices always run that engine. The engine must be installed locally; the
tool returns `needs_dependency` if absent. Video/audio references also require
ffmpeg. No software is installed by a runtime subtitle operation.

alass supports offsets, frame-rate differences and splits; ffsubsync can correct
offsets/frame-rate differences. The wrapper uses the whole reference, with a
1..540-second execution deadline, no 180-second sampling shortcut. Different
cuts, missing scenes/dialogue, signs-only tracks, commentary/dubs, or long silent
introductions can produce a bad alignment. A constant shift cannot fix all cuts.
Choose the reference deliberately; do not blindly retry engines on failure.

Output defaults to `<name>.synced.<extension>`. Input, reference, existing output
and subtitle styling/text are preserved. Input/output must be valid UTF-8/BOM or
UTF-16 timed text; explicitly convert a copy of other encodings first. Success
requires engine exit 0, newly created valid output, and unchanged cue count/text.
Timeout kills the engine tree. Nonzero exit, stale output, changed cues or invalid
timestamps are failures, not a successful shift reconstructed from a log.

`completed` means the requested adjustment ran. `timing_status: adjusted_unverified`
does not certify every line. Returned start/middle/end cue deltas describe what
changed, not independent dialogue verification. Review dialogue near beginning,
middle, end and edits; if editions disagree, finding a matching subtitle can be
better than trying to repair the wrong one.

References: [Torrentio sidecars](https://github.com/TheBeastLT/torrentio-scraper/blob/master/addon/lib/subtitles.js),
[Stremio subtitle matching](https://github.com/Stremio/stremio-addon-sdk/blob/master/docs/api/requests/defineSubtitlesHandler.md),
[SubDL API](https://subdl.com/api-doc), [ffsubsync](https://github.com/smacke/ffsubsync),
[alass](https://github.com/kaegi/alass).
