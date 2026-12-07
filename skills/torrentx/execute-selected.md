# Execute an agent-selected action

The agent owns research, sources, identity, constraints, release comparison and the final explanation. Use the native tools above and the domain guide first. The Python executor never searches titles, selects quality, or interprets natural-language requests.

After selecting the exact release/files, call only the MCP operation the user needs: `download`, `play`, `subtitle_search`, `subtitle_download`, `subtitle_repair_encoding`, `subtitle_shift`, `subtitle_sync`, or `execution_status` (`status` in the JSON CLI). Each is independent; downloading does not implicitly play a video, fetch a subtitle, or synchronize one.

When subtitles are requested or preferred, prepare them for that selected release while its download runs, or before calling `play`. Check the selected file's available tracks or search for an external match. If synchronization requires a file that is still downloading, wait for confirmed completion before using it as the reference.

For a ready cloud file on Windows, pass the same `provider_file` selector used for inspection or subtitle comparison directly to `play`, with the subtitle files you checked and chose and the exact `default_subtitle_path`. This opens the chosen file without another search or Torrentio lookup.

For an explicit TV request, use `play_on_tv`. Identify the paired device with
`action:"list_devices"`, then pass the exact selected ready provider file or
stream and the subtitles you inspected and chose. Use `wait_ms:12000` on
`action:"play"` to obtain a device receipt in the same call. If pending, use
`action:"status"` with the existing `session_id`. Tell the user in Telegram
that playback started only when the tool returns `playback_confirmed:true`.

For a local Windows aria2 download, use `download.on_completion` when the user has also requested subtitle extraction or synchronization and the inputs are known. Supply one named direct HTTPS link or one exact file path in an existing provider transfer, with its expected byte count. The watcher checks the exact download before processing the chosen track. Use the returned watcher ID for longer jobs. See [the watcher contract](postprocessing.md).

For one exact local P2P file on Windows, reuse the `torrent_files` or `inspect_torrent` result. Send its torrent reference and hash and the chosen file ID as `reference:{kind:"torrent_file",torrent:REFERENCE,info_hash_v1:HASH,file_id:ID}`, with only an existing absolute `download.output_dir` in the download options. Follow the original job ID. Use its `target_path` for subtitle extraction or synchronization once it reports completed.

On Windows, TorrentX submits and checks downloads on a Windows SSH host through its native Rust coordinator. The remote host uses its available downloader without installing TorrentX. Set `download.remote_wait_ms` up to 20,000 when you need a completion receipt immediately. Submission and receipt waiting share one SSH connection. In MCP, a pending TorBox job can also use the remaining wait to observe its existing coordinator. If the job is still pending, use `execution_status` with its original job ID.
Status for a remote job with one explicitly selected file normally returns just that file from the manifest. Set `execution_status.view:"full"` if you need the complete saved list.
If you already have a trusted SHA-256 for that exact remote file, pass `download.remote_expected_sha256`. For a provider manifest, supply one exact path in `selection.paths`. The worker verifies before putting the file at its final path and reports `integrity_verified:true` when it matches.
If you already prepared a chosen subtitle for that release, pass its absolute local path in `download.remote_subtitle_path`. The SSH worker puts it beside the one selected file with the same basename and the original SRT, ASS, SSA or VTT extension. The limit is 1 MiB. Check the returned `subtitle` receipt before confirming delivery. This option copies the prepared bytes, so complete any required synchronization before submitting it.

For MCP external subtitle discovery, use `subtitle_search` with `view:"compact"` and choose from `subtitles`. Each record retains the fields needed by `subtitle_download` and its match evidence. Each provider retains its status and candidate count.

Read [the JSON execution contract](execution.md) before calling it. Prefer the independent MCP tool. Without MCP, use a UTF-8 request file and invoke the Python entry point **relative to this SKILL.md**, regardless of whether the skill is installed in Codex, Claude Code, or Antigravity:

```powershell
# Set this to the absolute path of the skill directory you actually loaded.
$skillDir = 'C:\path\to\the\loaded\torrentx\skill'
python (Join-Path $skillDir 'ai_assistant.py') download --request 'C:\path\to\download-request.json'
```

A saved JSON request is data. Do not interpolate the user's words into PowerShell commands. The original native `torrentx agent` interface can still use stdin as described above.

Read `state`, `error`, and the result before explaining the outcome. `submitted` acknowledges submission. Confirm completion separately. `needs_selection` returns control to the agent's file-selection step. `waiting_provider` means the provider is preparing the chosen torrent. Use the returned `job_id` with `execution_status`; reuse the returned `transfer_id` if manual resume is needed. Set `wait_ms` up to 20 seconds to wait for a monitored local receipt or a remote worker. The remote worker is checked over one SSH connection. Standalone provider refreshes run once per call.

For local aria2 jobs, `execution_status` returns `state:"completed"` once it
verifies every submitted file. For one verified file, use the top-level
`target_path` directly for subtitle work. The receipt retains the original
submission state in `submission_state`.

When the job is still pending after a bounded wait and the user's task requires a later check or completion-dependent work, use the harness's supported timer if it permits task continuations. Schedule one check and retain the original job ID, selected file, and requested next action. On wake-up, check that same job. If it is still progressing, schedule the next check when useful. After verified completion, continue with the requested action and stop scheduling checks. On failure, stop the timer and handle the error. If the harness has no permitted timer, use its available bounded wait and report the pending state and job ID when you must end the turn. A timer only resumes the check. It cannot confirm completion for a downloader that reports submission only.

Report measured facts from native inspection separately from title claims and execution state. Never relay an executor result as a claim that a release is a Studio Master, a verified Remux, the best quality, or that a file finished downloading.

When locating, matching or adjusting subtitles, read [subtitles.md](subtitles.md).
It distinguishes embedded tracks, torrent sidecars and external candidates;
documents `torrent_subtitle_download`, release-aware `subtitle_search` and
`subtitle_sync` against selected audio/embedded tracks or a known-synced subtitle.
Matching evidence and `adjusted_unverified` timing are not a guarantee of synchronization.

For speed, prefer `compare_subtitles` (local/P2P/HTTPS) or
`compare_stream_subtitles` (Torrentio) to compare chosen candidates against a
full-dialogue embedded reference. All candidates share short samples and a
bounded read; repeated comparisons reuse the process cache. Choose the candidate
from the evidence. A supported constant offset can use independent `subtitle_shift`
without an external synchronization engine. Drift, contradictory or sparse samples
need further agent judgment; do not silently trigger a whole-video/audio fallback.

After choosing external subtitle records, optional MCP `prepare_subtitles`
downloads them and compares the ready files in one call, retaining your IDs and
per-stage failures. Use an existing absolute `output_dir` and fresh output names;
create a new directory first if needed. Encoding repair requires explicit `repair_encoding:true`;
there is no implicit timing shift or winner selection. See `subtitles.md`.
Use the connected MCP tools directly; do not repeat installation/path audits
during a media request. An absent tool indicates an older client build.

For one episode in a pack, list files once when exact selection is needed and
reuse its catalog/file ID; inspect only for a concrete verification need.
`find` samples typical episodes and is not an exact episode selector. Subtitle
search can run while inspection is running once work/episode identity is known.
Choose the reference from language/title/disposition evidence; never silently
take a signs-only track. Report total wall time from first search to ready
results, including startup and failures; warm/cache timings are separate metrics.

For indexed Matroska the timing reader skips media payloads and reports
`reference.evidence_source:matroska_subtitle_cue_index`. Other formats retain the
bounded packet path and may remain uncertain. Subtitle download encoding warnings
must be surfaced; `subtitle_repair_encoding` explicitly fixes a reversible mix-up
on a separate copy without changing timings. See the subtitle guide.

Cloud downloads accept all seven configured services: realdebrid, alldebrid, offcloud, torbox, premiumize, debridlink, easydebrid. Provider transfer IDs must carry their service. Respect waiting_provider, needs_selection and cache_miss; status never launches a download. See execution.md and the provider capability flags.
