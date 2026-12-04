# Agent workflow tools

The agent owns the work identity, source shortlist, release/file/reference choice,
and any decision to download or play. These additive native tools do not replace
the existing independent search, inspection, execution or subtitle tools.

## Progressive search

Call `search_start` with the same `search`, `analysis` and optional `limits` as
`search`, plus optional `max_results` (1–200, default 20). It returns `job_id`
without waiting for all sources. Call `search_status` with that ID when another
snapshot is useful, or `search_cancel` when the agent has enough evidence.

Each source contributes after it finishes. `pending_sources`, `done`, `revision`,
`elapsed_ms`, source failures and `result.partial` disclose coverage. A running
snapshot can change order as more results arrive. Cancel preserves the results
of completed sources; it does not claim coverage of unfinished sources. All
results remain name claims. Strict `analysis.filters` run before the display
cap, using the same merge/analysis implementation as blocking `search`.

Jobs live only in the current MCP process. There are at most four active jobs,
eight retained jobs in total, a 16 MiB result retention limit per job, and a
300-second completion TTL. Resource-limit failure discloses incomplete results.
Disconnect cancels and drains all jobs. Expired/restarted IDs return an error;
they never silently repeat network work. Poll at useful intervals (for example
one second), rather than creating a tight loop of agent calls.

```json
{"search":{"query":"Mushoku Tensei S02","category":"anime","sources":["nyaasi","animetosho_community_006"]},"analysis":{"target":{"title":"Mushoku Tensei","season":2},"filters":{"release_sources":["bluray"]}},"max_results":10}
```

See the MCP tool schemas for exact inputs. No provider account or Python process
is needed by the progressive search coordinator itself.

## Durable request state

`request_state` stores agent-authored progress under
`TORRENTX_CONFIG_DIR/torrentx-requests` (default `.gemini/config` in the user home).
No search, download, provider resolution, playback or subtitle adjustment occurs.

- `create`: `request` containing `search`, `analysis`, `agent_stage`, optional
  `selected` and `execution_job_ids`. Returns a new `request_id`, revision 1.
- `read`: `request_id`, including after a server restart.
- `update`: `request_id`, `expected_revision`, full replacement `request`, and
  optional `attach_artifacts`. Omitted attachments retain their original stamps.
- `list`: optional `limit` (1–100), `after_id` and `include_archived`.
- `archive`: `request_id` and `expected_revision`; preserves media, artifacts and
  all revisions. Archived records are read-only.

The chosen identity is either `torrent` (`info_hash_v1`, optional exact `file_id`),
`provider` (`service`, `transfer_id`, `file_id`), or `local` (`path`). Provider URLs
must be resolved afresh; credentials and signed URLs have no input field.
Do not put secrets in title/query fields. Execution IDs are references only;
read their current `execution_status` before claiming completion.

`attach_artifacts` accepts `{role,path}` records for local files up to 16 MiB.
Roles are `search`, `inspection`, `subtitle`, `reference_subtitle`, `sync_result`
and `other`. Only paths, byte counts, SHA256 and the chosen identity digest are
saved, not file contents. Reads flag `changed`, `missing_or_unreadable`, or
`stale_selection`; `unchanged` proves file identity, not translation or timing.
Changing selection does not silently rebind old evidence to the new release.
Attach freshly verified evidence explicitly after a change. The tool does not
infer a relationship between an artifact and a release from a filename.

A nonblocking OS file lock prevents concurrent writes; contention returns busy.
Updates also check revision and fail on conflict. Every write creates a flushed,
immutable revision and atomically renames it into place; a corrupt latest revision
is reported rather than reset or replaced. Limits: 512 records, 1000 revisions
per record, 32 artifacts/job IDs, 1 MiB per record. Interrupted `.pending` files
are never treated as committed revisions. Saving a stage such as `completed` is
an agent assertion, not fresh execution evidence. After a timeout/disconnect,
read the latest revision before retrying a write; do not blindly recreate work.

These native operations use `std::fs::File` locking (Rust 1.89+ to build).

## Subtitle diagnostics

Call subtitle_validate with the absolute local subtitle_path. The tool reads
SRT, VTT, ASS and SSA files up to 8 MiB. It returns a SHA256 of the bytes read,
cue counts, the first and last timestamps, summed active time with overlaps
counted once, and structural findings. It preserves the original file.

Supply media_duration_seconds for the exact release to get early or late
timing hints. The caller supplies this duration. Optional expected_language
(ar, en or ja) checks for corresponding script characters. The default
reading speed threshold is 25 estimated visible characters per second.

Review overlaps and signs or song styles in context. Both can be intentional
in styled subtitles. The report does not verify dialogue completeness,
translation quality, language or synchronization. Use a chosen dialogue
reference with compare_subtitles to check timing.

## Translation quality review

Use compare_subtitle_text on a selected reference and one to four local
SRT, VTT, ASS or SSA candidates in the same target language. Reference roles
are peer for that same language, original for original-language dialogue,
and pivot for a translation used as an indirect reference. Language and
reference role describe the caller's selection.

Use files for the same cut with compatible timing. If a constant offset has
already been measured, supply time_offset_ms. It is added to the candidate
timestamps for alignment, and the excerpts retain original file timestamps.
The tool groups overlapping cues, including one-to-many or many-to-one
segmentation. Dense simultaneous tracks and many-to-many groups report
ambiguous_overlap. Unpaired cues can result from edits, timing or signs.
They require context before they can support a claim of missing dialogue.

By default, six anchors span the reference cue order. Ask for up to twelve,
or use range_seconds with start and end to inspect a passage. Each candidate
reports whole-file alignment counts and excerpts for the shared anchors.
Excerpts show cue IDs, timestamps and bounded text. Original files are
read-only and identified by SHA256. Tool errors identify unreadable files
while other candidates can still return evidence.

The agent reviews fluency, consistency of names and terms, tone and idiom.
With an original reference it also checks meaning, negation, omissions and
additions in the shown dialogue. A pivot supports indirect findings and a
peer supports fluency and consistency comparisons. Cite timestamps and
specific examples, widen the sample when evidence is mixed, and disclose
uncertain alignments and coverage before giving a preference. Check
synchronization separately with compare_subtitles.

## Local season audit

Call audit_season with directory, season and episodes containing start and end.
Choose the season folder and the expected numbering from the user's request.
Use 0 as the starting episode when the user wants the prologue or episode zero.
The tool reads filenames such as S02E03, 2x03, E03, fansub episode labels, and
plain numbered files in the chosen season. Labeled ranges can cover multiple
episodes. Unnumbered files are reported separately and leave potential gaps
unresolved. Empty files, named extras and other seasons cannot fill a gap.

Arabic subtitle evidence is shown per file, including duplicates. Matroska
uses bounded track headers and other supported containers use bounded FFprobe.
Sidecars match the video stem alongside the video or inside an associated Subs
or Subtitles folder. Arabic filename labels and readable script evidence both
support an external subtitle. Unlabeled Arabic script is shown for review.
Missing means no Arabic subtitle evidence where checks completed. Unknown
covers failed or skipped inspection, unknown track languages and unresolved
sidecar text. A limited-only track may cover signs, commentary or forced lines.
Tracks and sidecars are identified so the agent can verify a specific file.

Recursion is on by default. The default embedded probe limit is 48 files.
Set probe_limit to 0 for directory and sidecar checks alone, or narrow the
episode range for an additional pass. Files and output are bounded. A gap
returned by missing_episodes can guide a follow-up search. Investigate
unresolved_episodes before searching for those numbers. The tool does not
search, play or download and does not edit the directory.

## Media identity

Use media_identity with action search, kind anime or tv, and the title query.
Anime uses the public [Kitsu API](https://hummingbird-me.github.io/api-docs/).
TV uses the public [TVmaze API](https://www.tvmaze.com/api). Candidates carry
provider IDs, year and source links. TVmaze supplies IMDb when available.
The agent chooses a candidate. Repeated titles and separate anime parts
keep their own identities.

Call action details with the selected provider and numeric id. Kitsu returns
entry titles, format and the episode count of that entry. TVmaze also returns
aliases and season records. An optional season number asks for the episodes
in that specific TVmaze season. Unnumbered special episodes remain unnumbered.
The episode order of a catalog need not match a disk or a release group's
numbering. A failed detail section is reported separately from the identity.

Both public lookups work without credentials. TVmaze data is available under
CC BY-SA and identities retain provider attribution links. The current tool
covers anime and TV. TMDB film lookup is left for an optional key-backed adapter.

## Episode follow-ups

monitor_list shows saved progress for the user's existing tracked_series.json,
including paused shows. monitor_check reads active entries and matching local
download watcher receipts. It reports saved progress and observed contiguous
progress separately, plus episodes_to_check and watchers that need review.
Pending downloads block repeat proposals. Both queries are read-only. Continue
to use the existing monitor workflow for registration and durable updates.
Accept an empty list when the user has no registered tracking entries.

Optional title and season filter the exact local entry. Queries support offset
and limit. For a TV airing check, provide the exact chosen tvmaze_id alongside
the title and season. The tool uses the TVmaze season listing and distinguishes
past listed air times, upcoming times, unknown dates and absent entries.
This checks the catalog schedule rather than release availability. Anime
follow-ups use the local snapshot in this version. The agent selects sources
and releases before requesting any separate execution action.

## Watch a folder for new videos

Call `subtitle_folder_watch` with `action:"start"`, a stable `name`, and an
absolute local `directory`. Existing files form the baseline. Use a harness
timer when available to call `action:"check"` with the same name every 30
seconds. A ready event requires the same size and modification time across
scans at least 30 seconds apart. Use a verified download receipt when available.

Use the reported `video_path` to inspect tracks and choose a subtitle. After
handling the event, call `action:"acknowledge"` with its `event_id`. Changed
files get new events. `action:"stop"` clears the named watch. The watch covers
the selected directory only and does not run searches, select subtitles, or
modify media.

## Watch for a movie release

Call `movie_radar` with `action:"start"`, a stable `name`, the exact movie
`title` and `year`, and alternative `filters`. For WEB-DL **or** Blu-ray,
pass `[{"formats":["webdl"]},{"release_sources":["bluray"]}]`. Optionally set
`aliases` and explicit `sources`. A title/year match and at least one complete
filter must match the release name or source evidence.

Use a harness timer, when available, to call `action:"check"` at the returned
interval. Notify the user of the matches, then pass their `release_ids` to
`action:"acknowledge"` to avoid repeating the alert. Inspect actual media
separately if asked. The agent chooses the release. `action:"stop"` removes the
named watch.

### Run saved watches without a harness timer

After registration, keep `torrentx followup-run folder WATCH_NAME` or
`torrentx followup-run movie WATCH_NAME` running on the device that owns the
watch. It emits JSON Lines for new events and errors. Use `--once` for one
complete check. Stop the process with Ctrl+C, or stop the named watch through
MCP. Event acknowledgment stays explicit. The runner does not choose an
edition or subtitle, download files, or send notifications to other services.

## Existing TorBox transfers

Use provider_library with service torbox. It reads the existing account's
torrent list through TorBox mylist using the same locally configured key as
provider_files. Optional query, info_hash_v1 and ready_only filters combine.
Use next_offset to continue; each call is bounded by limit (returned
transfers) and max_pages (provider requests). The offset counts raw scanned
rows, so a filtered page can be empty and still have more results. Refresh
is off by default and can request a fresh provider view.

Results carry transfer_id, title, hash when known, size, readiness and any
manifest file count. Readiness uses the provider's completion flags. A
library entry does not prove public cache availability or playback success.
Choose a transfer and call provider_files to see its exact files. The list
does not return signed URLs or add, start or modify transfers.
