# Agent-selected local media operations

These operations adapt useful ideas reviewed in 9jfcc/TorrentX commit
`d1f5c2947185f6d597c292c40a57055f8d833682`: volume reservations, subtitle
content deduplication, optional synchronization engines, detached download
monitoring and cross-volume mux staging. The MIT license is retained. No upstream
ranking, natural-language execution pipeline, subtitle censorship, forced
format conversion, replacement/deletion policy or bundled executable was copied.

The agent owns title/source research, release choice, subtitle/reference choice
and final reporting. Each operation is available independently through MCP and
`ai_assistant.py` JSON stdin. Nothing runs merely because a search returned it.

## Storage

`storage` with `action:"plan"` returns fixed-volume choices and space remaining
after other reservations. Supply the selected `size_bytes`, optional
`temporary_bytes`, explicit candidate `directories` and a relative output folder.
An omitted directory list scans fixed Windows drives. Use `relative_directory`
for the agent's folder policy (`Movies`, `Series/Title/Season 02`, `Anime`, etc.).

```json
{"action":"reserve","directories":["D:\\"],"relative_directory":"Movies","size_bytes":30000000000,"temporary_bytes":30000000000}
```

Only `reserve` creates directories/reservations. The chosen directory is returned
for an independent `download` call. `insufficient_space` never means choose an
undersized drive anyway. Reservations share a cross-process volume ledger; a lock
timeout fails closed. They deliberately do not expire or infer completion from
sparse file sizes. Explicitly release the returned ID when the allocation no
longer needs protection:

```json
{"action":"release","reservation_id":"RETURNED_ID"}
```

The ledger coordinates this executor's calls; it cannot stop other programs
consuming disk space. Muxing automatically reserves its own temporary copies and
releases those claims on exit.

## Subtitle duplicates

`subtitle_deduplicate` accepts `paths` for 1..32 already chosen subtitles. It
returns groups sharing ordered normalized cue dialogue, ignoring timing and
serialization styles. Arabic letters, diacritics and punctuation remain part of
the comparison. It never deletes files, selects the best translator, calls a
translation official, or establishes timing compatibility. Different timing
still needs independent comparison against the selected video's reference.

## Optional synchronization engines

`subtitle_sync` remains separate from search, download, playback and muxing.
Choose one local video or a known-synchronized `reference_subtitle_path`.
With a full subtitle reference, `auto` first checks a uniform common-FPS affine
model against EVERY ordered start/end, not just timing samples. Equal cue counts,
distinctive timing and at most 2 ms residual before AND after serialization are
required. This path reports `tool:torrentx_verified_affine`, checks the whole
supplied reference and preserves all original payload/formatting. It does not
establish completeness of the reference file or translation quality. Otherwise
`tool:"auto"` tries configured `lapse` first, with `alass` as fallback, using one
shared deadline (at most 540 seconds). Failure, LAPSE's uncertain verdict or
missing engine confidence, or inconclusive independent subtitle samples trigger
the fallback. LAPSE's `solid` verdict avoids an unnecessary second audio pass;
it never becomes independent or whole-track verification. `ffsubsync` and
`autosubsync` remain explicitly selectable. An explicit
`reference_stream` selects ffsubsync; `a:0`/`s:0` are indices within the kind.
Engines are never installed or downloaded implicitly.

Every accepted output must preserve cue count, cue text, original styling,
encoding and input files. A successful process alone yields
`adjusted_unverified`. An independent subtitle reference may yield
`verification.verdict:"compatible_samples"` only after three sufficiently dense,
distinctive timing windows agree. Sparse, periodic or unsupported evidence stays
uncertain. `whole_track_verified` is always false. The agent can still run native
`compare_subtitles` against the chosen video's embedded reference.

For a locally installed Lapse build, record its documented argv in
`sync-engines.json` under the normal config directory. Different products use
that name, so no CLI is guessed. Arguments must contain separate `{reference}`,
`{subtitle}` and `{output}` tokens. The first argument must be the existing
absolute executable. `alass`, `ffsubsync` and `autosubsync` can similarly use
configured argv prefixes, including an executable in an isolated Python venv;
otherwise its standard executable is discovered on PATH. Missing engines are
reported, not simulated. Do not copy credentials into this file.

AutoSubSync accepts SRT subtitles and a video/audio reference only. `auto` skips
it for subtitle-file references and other subtitle formats; explicit incompatible
requests fail before starting an engine. A nonzero engine exit (including an
uncertain or low-fit result) is not accepted as a successful synchronization.
For LAPSE 2.5, a suitable command is `["D:/Tools/lapse/lapse.exe", "{reference}",
"{subtitle}", "--output", "{output}", "--no-backup", "--no-cache", "--strict", "--json"]`.
Keep its DLL and VAD model alongside the executable. Do not add `--force` to
turn an uncertain fit into an accepted result.

## Verified mux to a new output

```json
{"video_path":"D:\\Movies\\chosen.mkv","output_path":"D:\\Movies\\chosen.with-ar.mkv","subtitles":[{"path":"D:\\Subs\\chosen.ar.ass","language":"ar","title":"Arabic chosen by agent"}],"working_directories":["E:\\"],"on_insufficient_space":"fail"}
```

`media_mux` uses FFmpeg stream copy and FFprobe. It verifies original stream
properties, total stream count and added subtitle language tags before publishing
a NEW MKV exclusively. Source video/subtitles and existing outputs are never
overwritten or deleted. Cross-volume scratch requires room to copy the complete
verified output back while retaining the original. Failure keeps inputs intact
and removes only owned staging files. `streams_verified` does not assert subtitle
synchronization, translation quality or a full packet-integrity scan.

If explicitly requested, `on_insufficient_space:"sidecar"` saves every selected
subtitle alongside the source video, preserving its extension. It does not choose
only the first one or delete the input. Collisions fail without replacement.

## Detached watcher after an explicit download

`download` returns a submission receipt by default. For a local Windows
transfer, set `download.client:"aria2"` and an existing output directory.
With a direct HTTPS link, supply `filename`. With an existing
`provider_transfer`, supply exactly one manifest path in `selection.paths`
and the selected file's size in bytes in the watcher plan. Put the plan in
`on_completion`, omitting
`target_path` and `download_job_id` because the tool binds them from the download.
The result contains both receipts. If the watcher fails after submission, use
the saved download job ID to recover without submitting again.
When the submitted provider receipt includes a larger manifest, the immediate
reply keeps the selected file and the total manifest count. The download job
retains its complete receipt.

For a previously submitted transfer, call `download_watch` separately:

```json
{"download_job_id":"RETURNED_DOWNLOAD_JOB","target_path":"D:\\Movies\\chosen.mkv","expected_size_bytes":30000000000,"timeout_seconds":3600}
```

The target must match exactly one acknowledged aria2 receipt. Cloud preparation
and legacy receipts without target identity cannot start a watcher. The worker
survives executor exit, uses a durable job record and a shared whole-job deadline,
and refuses duplicate starts (returns the existing `watch_job_id`). Use
`execution_status` with that ID. For a short transfer, pass `wait_ms` up to
20,000 to `download_watch` itself. It can return completed work in one call,
or the latest durable receipt and its job ID. If it reports
`reused_existing_watch:true`, it followed the earlier plan for that job.
Exact size, absent `.aria2` marker and file
stability establish local completion; optional `expected_sha256` additionally
checks integrity. Size alone is not a whole-file integrity claim.

Optional `sync_jobs` list exact input/output/reference/tool choices.

An optional
`embedded_reference` selects a `stream_index` or `tagged_language` and a NEW
absolute subtitle `output_path`. After verifying the download, the watcher
extracts that reference and passes it to each declared sync job. A job may
omit its reference path or repeat the exact extraction output path.
If the track is ambiguous, the final receipt
contains the choices and no synchronization runs.

Optional
`mux_request` contains exact subtitle records, a NEW output path, optional scratch
directories and insufficient-space policy. Every path is absolute. These are
explicit postprocessing instructions, not release/subtitle selection. Unknown
sync evidence stops at `needs_verification` before a requested mux; only an
explicit `allow_unverified_mux:true` authorizes proceeding without it. Originals
remain intact regardless. Failed/deadline jobs retain their outputs and results;
owned manifest/claim files are cleaned up. A watcher does not download a new
release, start playback, or release an unrelated storage reservation.
