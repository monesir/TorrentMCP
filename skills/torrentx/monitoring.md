# Episode follow-up for an agent

`series_monitor.py` stores tracking progress and prepares the next episode request.

In MCP, use `monitor_manage` with the exact title and season. Actions are
`add`, `update`, `pause`, `resume`, `record` and `refresh`. For a local
download, pass the episode, download job and matching watcher job to
`record`, then use `refresh` to save verified completion. For a completed
remote download, pass the episode and download job. The tool verifies the
remote receipt before advancing. Use `monitor_list` and `monitor_check`
for read-only inspection.
The agent researches the identity, searches chosen sources, selects the exact
release/files and calls the independent download tools. `check` does not search
the recent Real-Debrid library, pick a release, download subtitles or start a
download. This replaces the legacy automatic downloader so research and release
selection remain with the agent.

Paths follow `TORRENTX_CONFIG_DIR`, shared with the executor and setup wizard.
Existing `tracked_series.json` records, source preferences, private trackers and
passkeys remain preserved. Private tracker plans require P2P and seeding and
exclude debrid routing. Registration uses the supplied title/season; no title
resolution is performed as a hidden side effect.

```powershell
python series_monitor.py add "Chosen show" 2 0
python series_monitor.py check
```

The reply contains `needs_agent_decision`, the episode range, the quality request
and source policy. After explicit download submission, schedule `download_watch`
for its exact selected file. Record both returned job IDs:

```powershell
python series_monitor.py record "Chosen show" 2 1 DOWNLOAD_JOB_ID WATCH_JOB_ID
python series_monitor.py check
```

Only a matching watcher with `state:completed` and `completion_confirmed:true`
advances `last_downloaded_episode`. An acknowledgement alone remains pending.
The watcher can also wait for requested subtitle synchronization/muxing; uncertain
postprocessing does not advance progress. An out-of-order episode is remembered
without skipping the earlier gap. Pending and completed episodes are excluded
from new requests, including multi-episode drops.

A failed, unavailable or terminal unsuccessful watcher is returned to the agent
for review without automatically repeating the download. After explicitly
recovering the operation, add `--replace-failed` to `record` to replace that
pending watcher; active watchers cannot be replaced. A matching duplicate record
returns `already_recorded`. Desktop clients without a supported completion
watcher remain unconfirmed; this module does not invent their completion.
