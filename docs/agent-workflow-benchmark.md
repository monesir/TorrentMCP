# Agent workflow benchmark

Baseline is `136977c`. The sequential reads and immediate search status use
the same requests and code paths available on that baseline. The benchmark
runs both paths in one fixture MCP server with the same synthetic source and
TorBox set to `off`. It ran on `ssh pc` with an isolated configuration and
compared the evidence independently of elapsed-time metadata.

| Scenario | Calls before → after | Time before → after | Result JSON bytes before → after |
| --- | ---: | ---: | ---: |
| Two independent searches and a failed file-list lookup | 3 → 1 | 229 → 118 ms, median of five alternating runs | 4,244 → 4,458 |
| Wait for a progressive search to finish | 6 → 1 status calls | 330 → 263 ms | 13,651 → 11,229 |

Times cover MCP request and response through the in-memory client. The first
scenario uses a deterministic 100 ms source delay. The second uses a 250 ms
source delay and a 50 ms polling interval for immediate status calls. The
shared initial `search_start` is outside the status measurements. Bytes
count compact result JSON shown to the caller. They are distinct from token
counts and whole RPC message sizes. Batch replies add IDs and per-item outcomes.

The tests check strict release filters, the full per-call evidence, ordered
results, refusal of download and duplicate IDs, partial failure, and the
unchanged final search results after waiting. On new requests, normal search
continues to return candidates with cache evidence when configured. The agent
chooses the release and may batch independent checks of chosen candidates.
Downloads and playback still use their explicit tools. The fixture did not
measure live provider latency, model inference time, or the full download and
subtitle workflow.

Run `cargo test --locked --test mcp -- --nocapture --test-threads=1` with an
empty `TORRENTX_CONFIG_DIR` to reproduce the controlled checks.

## First-call wait and exact episodes

The controlled tests also ran on `ssh pc`. The first test uses a 650 ms
source delay and 50 ms baseline polling. The final strict-filter result is
identical, including release references. A separate deadline case returns a
job ID and confirms that resuming it returns the same result.

| Scenario | Tool calls before → after | Time before → after | Result JSON bytes before → after |
| --- | ---: | ---: | ---: |
| Controlled progressive search including start | 12 → 1 | 721 → 670 ms | 8,468 → 2,256 |
| Controlled 204-file pack, exact episode | 1 → 1 | Unmeasured | 16,532 → 567 |
| Public search, both modes hit the same source timeout | 25 → 1 | 6,141 → 6,016 ms | 137,354 → 7,610 |

The pack test compares a full compact catalog with the filtered compact
catalog. The latter keeps both video candidates, the Arabic sidecar's ID,
and the count of uncertain video filenames. The agent chooses the file.

The public search ran through stdio MCP on the same portable executable,
with an isolated profile, on `ssh pc`. It used `Sintel` (2010), the same two
sources, the same six-second source deadline, TorBox cache off, and 250 ms
baseline polling. Three attempts per mode always returned eight candidates.
Baseline calls were 25, 10, and 2. The three new calls each finished in one
round. The listed comparable timeout case returned the same eight references
from the completed source. On the other runs both sources completed and the
candidate set varied by one compared with the timeout set. Raw times for the
six attempts in order were 6,141, 6,016, 6,015, 2,297, 250, and 438 ms.

The call reduction is 91.7% in the controlled search and 96% on the
comparable timeout path. Elapsed time fell 7.1% and 2.0%, respectively.
These measurements count sequential exchanges with MCP. Antigravity CLI on
this SSH session requested Google authentication before it ran a prompt,
so model turns, cache with a live TorBox account, and download/subtitle
completion are outside this measurement.

## Independent reads, known episodes, and execution receipts

| Scenario | Tool calls before → after | Time before → after | Result JSON bytes before → after |
| --- | ---: | ---: | ---: |
| Ten independent strict search reads | 10 → 1 | 1,002 → 322 ms | Unmeasured |
| Pack listing and verified episode inspection, cold caches | 2 → 1 | 956 → 635 ms | Unmeasured |
| Wait for a locally monitored execution record | 14 → 1 | 856 → 912 ms | Unmeasured |
| Subtitle search with 24 candidate records | 1 → 1 | Unmeasured | 16,628 → 5,676 |
| Unchanged partial-search snapshot | 1 → 1 | Unmeasured | 1,159 → 273 |

The first two rows ran on `ssh pc`. Ten reads use an 80 ms fixture and compare
all ten full result values after excluding timings. The cold P2P run used
bundled rqbit and ffprobe, a real controlled seeder, separate inspection caches
and a generated five-track Matroska file. Both paths verified the exact same
file and streams. This is one portable CLI timing sample, including process
startup. The local workflow test also confirms ambiguous ranges return choices
and open no file. The portable run verified the selected Arabic sidecar's bytes
and stopped its seeder. Its logs are under `exact-episode-portable-cold-2` in
the isolated test directory on `ssh pc`.

The receipt test uses an 800 ms controlled completion and confirms the same
receipt, identity and bytes. Internal polling trades bounded notification lag
for fewer agent calls. Existing pending provider/remote refresh behavior stays
one check per call. The subtitle fixture keeps every selectable requested-
language record with its match evidence and provider failures. Revision-aware
progress returns pending source status with unchanged=true when a caller
already has the current partial results; it still returns full final evidence.

## Preferences, skill context, and subtitle sampling

On `ssh pc`, an isolated TorBox profile with a saved `only` preference and no
configured key withheld unverified rows. An explicit `off` override in the
same fixture returned 20 release rows. Both paths returned the saved size
ranking hint. Connecting through MCP now takes one call for search instead of
one preference-file read followed by a search call. The default skill text is
5,238 UTF-8 bytes, down from 28,135 (81.4%); links keep detailed instructions
available. These are file sizes, without a tokenizer or model invoked.

In the generated Matroska test on `ssh pc`, four concurrent subtitle comparisons
of the same cold reference fetched 12 identical HTTP range requests before
coalescing and 3 afterward. The charged byte total fell from 76,304 to 19,076
(75%). Wall time was 122 ms versus 113 ms for this paired fixture. All four
candidate records agreed within 12 decimal places for floating-point fields,
including compatibility, the fixed offset, drift, and the inconsistent cut.
The verifier also checked all 470 extracted subtitle cues against the original,
compared ASS extraction with an independent FFmpeg demux, and preserved the
originals. Both the MCP process and fixture HTTP server stopped cleanly.

The portable tagged-language extraction fixture on `ssh pc` replaced track
listing plus extraction with one call. The same 470-cue file had identical
SHA-256. The measured path was 40 → 32 ms and 84,612 → 80,516 charged bytes.
A sparse Matroska test verifies Arabic output byte-for-byte and confirms that
untagged, multiple and signs-only tracks leave selection to the caller.

Portable `typed-mcp-portable-1` passed exact equality for all computed subtitle
results, including the underlying floating-point values. Internal batch replies
now carry the values without rendering and reparsing each subreply's JSON. The
read-only batch rejects provider-enqueue consent on stream inspection; approved
provider mutations still use the standalone tool.

MCP initialization guidance went from 6,171 to 1,946 UTF-8 bytes and now
routes ordinary TorBox checking through search first. The static tool definitions
are built once per process. In the debug fixture, rebuilding the 42-tool schema
64 times took 1,542,818 microseconds, versus 3 microseconds for cached lookup.
This isolates schema construction from response encoding, transport and agent
inference. The suite confirms the cached schema equals a fresh build.

Twelve identical subtitle-track decisions on `ssh pc` kept all twelve request
IDs and identical track data while sharing one cold header read. Twelve serial
MCP tool calls took 398 ms and twelve physical range reads. The previous batch
used one tool call and still made twelve range reads in 107 ms. The new batch
used one tool call and one range read in 35 ms. Against the original serial
path this is a 91.7% reduction in tool calls and physical reads and a 91.2%
reduction in elapsed time. The controlled server imposed a 30 ms delay on
these repeated range requests. This is evidence for duplicate reads, not for
independent files or for all workflows.

## Download and subtitle synchronization with a real agent

On `ssh pc`, an authenticated Codex CLI session called the actual MCP server
and authorized one local aria2 transfer from an isolated loopback TLS fixture.
The watcher verified SHA-256. The 100-cue Arabic SRT fixture had a controlled
FPS mismatch and a 7.3-second offset. The before and after runs used the exact
same video and Arabic input. Audits are under `download-subtitle-agent-6` on
the test host. Use `scripts/verify-agent-download-subtitles.py` to reproduce.
Schannel's fixture-only launcher uses the loopback server's test certificate
without changing the system trust store.

| Agent route | MCP calls / dependent tool steps | Top-level agent turns | Elapsed time with the agent |
| --- | ---: | ---: | ---: |
| Before this change, from `27d8f9b` | 6 | 1 | 47.219 s |
| Bounded watcher wait and one-call tagged extraction | 4 | 1 | 42.844 s |
| Watcher wait, extraction and synchronization together | 2 | 1 | 30.891 s |

The two-call route saves 66.7% of calls and dependent tool steps and 34.6% of
wall time in this pair. All three routes saved an identical synchronized SRT
(SHA-256 `f1bf92fc13ecaa189936899b2decf52130f480fce80b8d8e6abdecaa4ab1a3a8`),
with a maximum 1 ms error across 200 cue boundaries. The fused run explicitly
checked the download receipt's integrity verdict, one HTTP request, identical
Arabic dialogue, and preservation of the source file. The CLI exposes one
top-level turn per run, not a counter of every internal model request. The
transfer includes a fixed six-second server delay; this is not a TorBox or
Antigravity result.

A second pair in reverse order, under `download-subtitle-agent-7`, reproduced
6 → 2 calls and 50.360 → 31.422 seconds with the same SRT digest. The trace
shows roughly 12 seconds before the first fused tool call and 8.9 seconds
between its two calls. These intervals include client startup and model/service
latency. The fixture transfer's six-second floor already exceeds one tenth of
either measured baseline end-to-end time.

With the explicit `download.on_completion` plan, the same agent and fixture
completed the workflow using one MCP call and one dependent tool step. Two
single-call runs in `download-subtitle-agent-7` took 39.047 and 34.375 seconds.
The entire tool call itself took 6.594 and 6.421 seconds, including the
six-second transfer delay. Both runs verified one download, identical video and
Arabic dialogue, and the exact same synchronized SRT digest and 1 ms maximum
timing error. Relative to the 50.360-second baseline in that directory, calls
fell 83.3% and elapsed time fell 22.5%–31.7%. The separate two-call route was
faster in this sample despite using another exchange. Startup and final-model
response varied enough to reverse their wall-time order.

This one-call plan is for explicitly named, direct HTTPS aria2 downloads on
Windows. Provider transfer waits and the separate `download.remote_host`
launch path retain their existing contracts. The isolated loopback fixture
launcher disables CA verification only for its local test URLs because the PC
aria2 build uses Schannel. The downloaded bytes are independently checked by
SHA-256, and no trust-store setting is changed.

### Remote worker status over one SSH connection

On `ssh pc` a controlled PowerShell fixture moved an 8,192-byte output into
place and atomically published completion after 12 seconds. Two immediate
status calls took 12.146 seconds. One bounded call took 12.164 seconds and
returned the same terminal state and exact byte count. The wait stays on the
destination and does not alter or restart the worker. This test measures real
SSH and the worker receipt path, with a controlled writer in place of a
provider download. Reproduce with
`python scripts/verify-remote-status-wait.py --host pc`. Six remote-download
Python tests and 69 Rust execution tests passed.

A direct HTTPS submission to an occupied destination on `ssh pc` kept the
existing file intact and returned `remote_target_exists` in every trial.
Skipping the duplicate preflight reduced SSH connections from two to one and
median time from 1,556 to 790 ms across three runs per path. The matched trial
times were 1,616/1,556/1,512 ms before and 790/768/1,937 ms after. This measures
destination rejection. Provider-backed submissions preserve their preflight
before any provider-side action.

The follow-up run returned the same 8,192-byte receipt in one connection
versus eleven immediate connections (12.181 versus 12.358 seconds). The
connection count depends on individual SSH startup times and the poll cadence.
When the caller's budget ran out before completion, the reply retained
`downloading`, 4,096 bytes and a measured zero-rate sample. A later check
on the same job returned completion. A bounded wait now checks partial-file
sizes for the outgoing progress sample only, avoiding intermediate size
queries whose results would never be returned.

### Remote HTTPS submit and completion in one call

On `ssh pc`, a real remote downloader fetched the same public RFC text four
times into separate paths. The prior submit-plus-status sequence used three
and two calls/connections (2,929 and 2,095 ms). With `download.remote_wait_ms`,
both transfers returned a terminal receipt from the submit call over one SSH
connection (2,232 and 2,280 ms). Every complete file was 18,504 bytes and had
the same independently read SHA-256. Median time was 2,512 versus 2,256 ms;
the faster old run still beat both new runs. These are executor calls through
the actual Python bridge and SSH worker, without a model turn or provider
credentials. A separate test verifies that an interim downloading state can
be resumed by the same job ID.

### TorBox handoff with one manifest read

The coordinator passes the freshly read ready manifest to the delivery
operation. It checks the service and exact transfer ID before preflight,
retains the destination check, and resolves links only for the selected files.
The same job and transfer IDs survive the handoff.

In four alternating runs with a controlled TorBox adapter and a real HTTPS
download on `ssh pc`, manifest requests dropped from two to one. Both routes
made one link call, two SSH connections, and selected the same file with the
same downloaded SHA-256. Before samples were 3,340 / 3,340 ms and after
samples were 3,166 / 3,147 ms. The fixture imposed 180 ms per manifest
request. These times do not measure the live TorBox API or model turns.

Provider file selection now scans the manifest once and keeps the caller's
path order. On `ssh pc`, medians for one, 24, and 1,000 requested files out
of 8,000 were 1.047 → 0.956 ms, 7.914 → 0.965 ms, and 314.690 → 1.157 ms
(six alternating pairs per size). All selected records were identical.
Missing paths, duplicate matches, case mismatches and non-video paths
remain rejected. These are selection timings without provider or SSH
latency in the measured region.

### Episode selection in an existing provider transfer

`provider_files.episode_filter` narrows a cloud manifest before it reaches
the agent. In a 1,204-file fixture on `ssh pc`, the result shrank from
75,008 to 379 JSON bytes. It retained the exact episode, the overlapping
two-episode candidate, the Arabic sidecar, all three original file IDs,
and the count of one uncertain video. The transfer readiness was identical.
A request without the filter still receives the full manifest. All 19
provider-file tests passed on the PC. This is a payload-size measurement
and does not measure provider network speed or model turns.

### Exact TorBox hash lookup

When TorBox's fresh account list already contains one matching ready
transfer with a complete manifest, the catalog uses that row directly.
In a controlled provider test on `ssh pc`, this reduced HTTP calls from
two to one and produced the same complete catalog. Sparse or pending
rows still trigger the detail request. A detail response with a different
hash is rejected. All 20 provider-file tests passed on the PC. This test
measures HTTP call count against a loopback fixture.

### Link preparation for multiple selected TorBox files

The existing single-file link requests now overlap, with at most four
in flight per transfer. Each result remains bound to its file ID and
the delivery list retains the caller's order. A controlled fixture on
`ssh pc` deliberately returned the second file first. The two links
took 285 ms sequentially and 170 ms concurrently, with two HTTP calls
in both runs and identical file names, URLs and delivery order. All 21
provider-file tests passed. This measures link preparation against a
loopback provider fixture.

### One requested local follow-up for a provider file

The same `download.on_completion` plan accepts an existing provider
transfer with exactly one selected manifest path and explicit local
aria2 options. The output path is derived with the same filename rules
as the downloader. The watcher still binds to the exact acknowledged
aria2 receipt and uses its existing size and optional SHA-256 evidence.
A remote host and an ambiguous selection are rejected before submission.
On `ssh pc` all 74 execution unit tests passed. A real-provider/model
comparison of this additional route has not been measured.

### Controlled TorBox download and subtitle workflow

On `ssh pc` a fixture-only build from `b07ce9f` pointed the TorBox
adapter at a loopback account API. The real MCP server selected episode
2 by its exact manifest path, fetched only that file's link, ran aria2
against a local HTTPS source, verified SHA-256, extracted the English
track and synchronized the original Arabic subtitle. Both routes used
the same executable, inputs, and fixed six-second transfer delay.

| Route | MCP calls and dependent steps | Wall time, two runs | Total result JSON |
| --- | ---: | ---: | ---: |
| Separate tools, bounded wait | 5 | 6,437 / 6,438 ms | 5,782 / 5,785 bytes |
| Explicit download completion plan | 1 | 6,500 / 6,406 ms | 5,048 / 5,049 bytes |

All four runs made one manifest request, one request for the selected
file's link, and one media download. All verified identical video bytes
and unchanged Arabic dialogue. The synchronized SRT digest was identical
in every run, with 1 ms maximum error at 200 cue boundaries. Tool and
dependency count fell 80%, and the measured elapsed time was effectively
unchanged. The model attempt ended before any tool call because the
Codex workspace was out of credits. The table measures a replay client
and supplies no model-turn or model-wall-time measurement.

Reproduce with `scripts/verify-agent-download-subtitles.py` and
`--provider-fixture --client replay`. Build a separate fixture executable
by changing the TorBox base in `src/execution/provider_files.rs` to
`http://127.0.0.1:49477/v1/api` in a copy of the source. Run the fixture
sequentially using modes `before` and `single`, distinct trial labels,
and the same root. No installed binary or configured TorBox account is used.
Audits are under `download-subtitle-provider-agent-1` on the test host.

For a successful submitted completion plan, the immediate nested download
receipt includes only the exact selected entry if a larger manifest was
returned. It keeps the manifest count and submission evidence. The saved
job retains the full receipt. On `ssh pc`, the nested receipt for a
1,200-file fixture shrank from 84,339 to 280 JSON bytes. Missing or
ambiguous matches are left intact. All 75 execution unit tests passed.

### Repeated reads of a completed remote download

The first completed SSH worker receipt is retained in the existing
local job record. A later status read can return the same completion
evidence even if the host goes offline. Pending and unreachable replies
leave the original job available for a live status check.

A real remote download on `ssh pc` produced the same 18,504-byte fixture
with the expected SHA-256. Each timed run then read that same job five
times from a new isolated local profile. The baseline made five SSH
calls in 3,836 / 3,854 ms. The changed path made one SSH call in 800 /
765 ms, with every returned receipt identical. The five client requests
are unchanged in this benchmark. No model inference is included.

### Verification before publishing a remote file

The remote worker compares an explicitly supplied SHA-256 before moving
the downloaded file into its final path. The completion receipt retains
the verdict, and a mismatch leaves no published file or partial file.
Receipt readers allow the worker to atomically replace the status
snapshot while it is open.

On `ssh pc`, two alternating successful runs of the same 18,504-byte
fixture took 3,033 / 2,419 ms with a separate SSH checksum request, and
2,118 / 2,177 ms with one connection and worker-side verification.
Independent rechecks outside the timed window confirmed identical bytes.
A wrong digest returned `remote_integrity_mismatch`; the target and
partial paths were independently confirmed absent. No provider account
or model was used in this test.

### Deliver a prepared subtitle with an SSH download

`download.remote_subtitle_path` attaches one locally prepared subtitle
to one chosen remote file. The SSH worker verifies the subtitle bytes,
writes them beside the selected file, and acknowledges both. TorBox
waiting preserves the selected bytes even if the original changes
while the provider is preparing the torrent.

On `ssh pc`, two alternating runs used the same 18,504-byte HTTPS
fixture and the same Arabic SRT, including its UTF-8 BOM and CRLF.
The separate download and SCP routes took 2,944 / 2,604 ms and two
connections. The combined request took 2,187 / 2,200 ms and one
connection. Independent remote hashes matched both inputs, and the
local SRT remained unchanged. An existing remote subtitle was
preserved and prevented submission. A wrong media digest published
neither file. This measures file delivery and does not time subtitle
search, synchronization, or model inference.

### Overlap the owned TorBox lookup with SSH preflight

An existing TorBox transfer can be read while the destination is
checked. Link requests and remote submission still wait for a
successful preflight. Magnet additions and providers that may change
cloud file selection retain their sequential checks.

On `ssh pc`, two alternating paired runs with a controlled TorBox
adapter and the same real HTTPS file took 3,411 / 3,644 ms with serial
checks and 2,964 / 2,973 ms with overlapping checks. The provider
fixture imposed 650 ms on the account lookup. Every run made one
lookup, one selected link request and two SSH calls, and delivered the
same SHA-256. The negative test checked that a rejected destination
requests no link and starts no transfer.

### Keep one selected entry in a remote download reply

The immediate reply for a submitted or completed remote download with
one exact selected path includes that file, the total manifest count,
and the original completion and transfer evidence. The local job
still records the full manifest for subsequent status reads.

The isolated 1,200-entry test on `ssh pc` measured 87,890 JSON bytes
for the full status and 326 for the selected-file reply. It verified
the original file ID, job ID and transfer ID. Missing and ambiguous
matches retain their original list. All 15 remote-download tests passed.

### Keep remote status replies focused on the selected file

New remote jobs record the exact requested path alongside the saved
result. After submission, Rust status reads and live Python status
both return just that selected entry by default. Pending provider
results, ambiguous matches and old jobs without a recorded path keep
their original list. `execution_status.view:"full"` reads the entire
saved receipt.

On `ssh pc`, a native 1,200-entry fixture returned 44,671 bytes in
full view and 269 bytes in compact view. It retained the file, transfer,
and job identity and completion verdict. The Python test separately
confirmed that persisting a live completion keeps the full manifest,
and that both views read it after one SSH request. All 76 Rust
execution tests and 16 Python remote-download tests passed.

### Wait for the pending TorBox coordinator from the download call

A remote MCP download with a requested wait can observe the existing
provider coordinator in the same call. It uses only the remaining wait
budget and the original job ID. The coordinator still owns provider
polling and remote submission.

On `ssh pc`, a simulated coordinator published the matching download
and subtitle receipts after 350 ms. Separate download and status
calls took 523 ms. The combined call took 514 ms and returned the same
transfer ID and integrity verdict. This compares bridge calls with a
controlled coordinator. All 77 execution tests passed.

### Check early provider readiness during an explicit wait

The coordinator retains its initial check and normal 20-second cadence.
An explicit wait can add up to two checks at about 3 and 9 seconds,
with time left for remote delivery. A provider failure restores the
ordinary retry cadence.

With a controlled TorBox adapter ready at 4.5 seconds and real HTTPS
delivery to `ssh pc`, the unchanged worker finished in 23,001 ms.
The changed worker finished in 12,040 ms, with the same selected file,
one link request and identical SHA-256. The successful pair had two
and three provider reads respectively. This is a latency improvement
in exchange for one extra read in this case. The 17 remote-download
tests passed on the PC.

### Read local subtitle candidates before contacting Torrentio

Cloud comparison validates and parses its local subtitle candidates
once, then passes those parsed cues into bounded matching. An existing
but empty subtitle file returns a candidate-specific error before any
provider resolution, including when resolution was explicitly permitted.
Mixed valid and invalid candidates continue through the existing
permission gate. One deadline covers parsing, resolution and sampling,
including the fractional seconds left after resolution.

The regression and the full library suite ran on `ssh pc`: 210 tests
passed and two were skipped by their existing test configuration. The
fixture verifies that the unreadable case exits before resolving a
stream. It does not measure live provider or model latency.

### Compare subtitles directly against an existing provider file

The subtitle comparison accepts the same exact provider file reference
as stream inspection. It can use a ready owned file without a separate
Torrentio lookup. The bounded read takes the known manifest size when
available. The tool rejects ambiguous source arguments and ignores no
provider-side permissions: Torrentio authorization is only for its own
resolution route. Signed URLs and private cache identifiers are kept
inside the resolver.

The execution suite on `ssh pc` passed 78 tests. The new test verifies
the exact-file path selects the isolated provider profile, rejects
incomplete identities or caller-provided URLs, and stays separate from
Torrentio consent. A live paid-provider or model timing was not taken.

### Compare against a uniquely tagged subtitle track in one operation

Comparison and subtitle preparation accept an explicit language tag
instead of a global stream index. The bounded Matroska read verifies
that exactly one eligible track matches. Ambiguous results return the
track choices. If the chosen track is unindexed, the bounded packet
fallback uses that same global index.

The indexed Matroska fixture on `ssh pc` produced the same global
stream index and all 30 timing samples. A separate catalog pass plus
sampling made three gateway reads in 1,340 / 1,063 microseconds.
The combined selection and sampling made two reads in 623 / 553
microseconds. These are local fixture timings for reference reads,
without provider, model, or MCP transport latency. All 214 library
tests passed, with two pre-existing ignored tests.

### Prepare chosen subtitles directly for an existing provider file

`prepare_subtitles` accepts the same exact `provider_file` selector
as inspection and cloud comparison. One request saves the chosen
subtitle candidates and compares the readable files against the
specified cloud reference. Previously this cloud route needed separate
subtitle download and comparison calls. If none of the selected
subtitles can be prepared, the reference is not resolved.

The 215 Rust library tests passed on `ssh pc` with two existing ignored
tests. They cover the exclusive source contract, the native provider
comparison route, and preservation of successful subtitle results
when another candidate fails. The reduction is in required tool
steps. This change has not been timed against a live debrid account.

### Reuse reference windows across subtitle timing hypotheses

Timing comparison prepares the reference intervals once per window.
The candidate-side interval buffer is reused across offsets, and
ordered cues are narrowed to the requested onset window without a copy.
The scoring inputs, tie-breaks, and coverage requirements are unchanged.

On `ssh pc` an isolated binary ran both Rust implementations on eight
paired fixtures with about 1,200 candidate cues each, including offsets,
frame-rate drift, jitter, and ambiguous timing. The complete timing
results were identical. The debug-build batch took 105 / 104 ms before
and 87 / 91 ms after. All 216 library checks in that build passed,
including the paired comparison, with two pre-existing ignored tests.
This measures scoring time and no model or network latency.

#### MCP verification with a provider unavailable

A replay client called the actual MCP executable on `ssh pc` with an
empty isolated provider profile. In four alternating runs, the selected
synthetic WebVTT downloaded over HTTPS and its bytes matched the
independently expected file. Both routes returned the identical
`Provider API key is not configured` error for the cloud reference.
The combined route returned a partial result containing that error
and the original successful download receipt.

Two separate tool calls took 485 / 449 ms; one combined call took
480 / 470 ms. This exercises the real tool boundary and partial result
contract. It does not establish successful cloud comparison, provider
latency savings or model-turn speed.

### Prepare two selected subtitles and compare them through MCP

A replay client on `ssh pc` used the same generated Matroska reference
and two selected SRT downloads over HTTPS. Two downloads followed by a
comparison took three calls and 629 / 601 ms. The combined
`prepare_subtitles` call took 471 / 494 ms. Both saved the exact
expected bytes and returned identical candidate evidence, including the
compatible result and the measured 7.3-second offset. Both charged
4,961 bytes in two reference reads. This measures the successful local
reference path with public subtitle HTTPS, without a paid debrid
account or model inference.

### Reuse the timing calculation for identical cue sequences

Candidates with exactly equal parsed cue timings share one score within
the same comparison. The result still contains each candidate's ID,
path, and original verdict. Different timings are still scored separately.

On `ssh pc` an eight-candidate fixture with two distinct cue sequences
reduced internal scoring calls from eight to two and took 33.750 /
33.884 ms before versus 8.315 / 8.843 ms after. The complete result
matched in both modes, including the candidate with a 7.3-second
offset. All 216 library tests passed and two existing tests were ignored.

### Restrict subtitle offset voting to feasible cue pairs

The matcher advances through ordered candidate onsets and counts only
pairs within the requested time range. It keeps the 100 ms rounding,
ranking, tie-breaks, and all downstream timing checks.

On `ssh pc` the old and new scoring code ran against the same 40 cases,
including five maximum-offset limits between 1 and 120 seconds.
The complete JSON verdicts matched. The batch took 714 / 747 ms
before and 233 / 238 ms after in the debug fixture. All 216 library
checks in that build passed, including the paired comparison, with
two existing ignored tests.

### Paired TorBox delivery and subtitle timing with Codex CLI

An authenticated Codex CLI on `ssh pc` executed both routes against
the same fixture-only binary, exact provider file, source MKV, and
100-cue Arabic SRT. The TorBox lookup and link endpoints were
controlled. aria2 downloaded through HTTPS and the real watcher
verified the bytes before extracting the English reference and
synchronizing the Arabic subtitle. The benchmark prompts specified
which route to use. The six-second fixture transfer was identical.

| Metric | Separate tools | Completion plan |
| --- | ---: | ---: |
| MCP calls and dependent tool steps | 6 per run | 1 per run |
| User-facing turns reported by the CLI | 1 per run | 1 per run |
| End-to-end wall time | 53.890 / 50.344 s | 38.172 / 34.828 s |
| Sum of tool-result JSON | 6,147 / 6,148 bytes | 5,004 / 5,015 bytes |
| CLI-reported input tokens, including cached tokens | 231,212 / 220,134 | 78,707 / 78,835 |

The two-sample midpoint moved from 52.117 to 36.500 seconds, a
29.97% reduction. MCP calls fell 83.33%. The CLI exposes one top-level
turn for each run. It does not expose inference-round counts as a
separate metric. All four runs preserved the original inputs,
delivered identical video and synchronized SRT bytes, and measured a
1 ms maximum error over 200 cue boundaries. The one lookup, one
selected link request and one media fetch were constant. This
exercises a real agent and synthetic TorBox responses. The paid
provider service, Antigravity, and freeform release search are outside
this comparison.

Audits are under `download-subtitle-provider-agent-2` on the test host.
The verifier checks the required tool sequence and reports the CLI's
aggregate token counters when the client exposes them.

### Materialize only the resolved entry in a ready TorBox manifest

Exact TorBox link resolution validates every manifest row and rejects
duplicate identities, then materializes just the selected file. Full
catalogs and pending-transfer receipts still include all entries. On
`ssh pc` the same 8,000-file manifest took 41.918 / 43.805 ms when
materializing all rows and 11.469 / 12.049 ms for the selected row.
The selected record and malformed-manifest outcomes matched. This
measures manifest processing without provider requests. All 217
library tests passed with two pre-existing ignored tests.

### Accept the exact shared subtitle reference when repeated

The first full search-to-subtitle agent trace found a legitimate
compatibility issue. The agent supplied the extraction output path
as the sync reference as well. The previous watcher required the
redundant field to be omitted and rejected the plan before submission.
The watcher now accepts that exact resolved path and normalizes it
into the shared reference. A different path or additional reference
stream is still rejected.

In the next real-agent run on `ssh pc`, the same redundant field
was accepted and the agent completed the download and subtitle work
in one download call. The synchronized subtitle digest and 1 ms
maximum error matched the earlier run. All 217 library tests passed.

### Search, select an episode, download and synchronize with a real agent

The `--include-search` benchmark starts with the title and constraints
and lets the agent choose the release and exact manifest path. It
uses an isolated Jackett registry and a TorBox response fixture with
one eligible cached release, one faster-seeded but uncached release,
and one cached release that fails the quality filters. The watcher
compares the completed output against the same generated input used
by both routes.

| Paired run | Separate route | Combined route |
| --- | --- | --- |
| Original search guidance, same binary and prompt constraints | 8 MCP calls, 79.391 s, 24,357 result JSON bytes | 4 calls, 67.703 s, 12,395 bytes |
| Pack-aware guidance and the same explicit permission for packs | 9 MCP calls, 77.219 s, 20,970 result JSON bytes | 3 calls, 69.359 s, 10,777 bytes |

The second pair used the same executable and inputs. The separate
route retried an invalid episode selector, so the harness correctly
reported that its expected tool sequence did not pass. The cached
release and exact file selection still verified. The combined route
passed the strict sequence and made 66.7% fewer calls and took 10.2%
less wall time than that separate run. The first pair shows that
removing a call does not guarantee a proportional drop in wall time.
All four runs returned one user-facing turn, performed one media
fetch and produced byte-identical synchronized subtitles with a
maximum 1 ms cue-boundary error. The 1080p Remux constraint was
verified as a release-name claim in this controlled fixture.

Audits are under `full-workflow-agent-2` on `ssh pc`. Build the fixture
from a source copy with the loopback endpoints in both
`src/torbox_cache.rs` and `src/execution/provider_files.rs`. Run the
existing verifier with `--provider-fixture --include-search`, using
`before` and `single` against the same root and distinct trial labels.
Use sequential runs because the fixture binds one port.

The agent also reused the search target's exact range format in
the file selector. File filters now accept a single number or a
range with identical start and end. Both forms normalize to the
same file filter. Multiple episodes and conflicting selectors
are rejected. The full library suite on `ssh pc` passed 218
tests, with two pre-existing ignored tests.

### Inline TorBox episode evidence

On `ssh pc`, the separate route and the inline route used the same
fixture executable and the same reduced-context Codex CLI settings.
The inline route returned the episode path and existing transfer ID
with search; the agent chose it before explicitly calling download.
An additional cached 1080p Blu-ray encode tested that the Remux
condition still excluded it. Both routes saved the same video bytes
and byte-identical Arabic subtitles. The maximum boundary error was
1 ms across 100 cues. Neither added a cloud transfer.

| Full request | MCP calls | Observable MCP batches | Wall time | Result JSON bytes |
| --- | ---: | ---: | ---: | ---: |
| Separate route | 9 | 9 | 60.312 s | 21,108 |
| Inline ready episode and completion plan | 2 | 2 | 49.578 s | 10,712 |

The observed call and batch counts fell 77.8%, elapsed time fell
17.8%, and result JSON fell 49.3%. The separate route repeated
`provider_files` once and failed the exact expected-route check.
Its final episode selection, download and subtitle output passed.
The inline route passed both the exact route and strict selection
checks. Both runs used one user-facing turn. The CLI marks observable
tool batches and final turns, and does not report private inference
rounds. Timings cover the entire local Codex request, including startup.

With normal host context the inline attempt took 60.906 s and three
calls. It fetched and synchronized the right file, but it used
`analysis.constraints` and did not satisfy the strict candidate-set
check. The separate attempt took 86.047 s and nine calls with the
same delivered bytes. These two runs are excluded from the verified
speedup. The default tool guidance now identifies `analysis.filters`
as the home for mandatory requirements.

Use `--inline-owned-episode` with `--mode single --include-search
--provider-fixture`. Add `--lean-agent` to both sides to reproduce the
reduced-context case. The fixture substitutes Jackett and TorBox
responses. The Codex agent, aria2 copy, file integrity checks,
subtitle extraction and synchronization ran for real on `ssh pc`.
Audits are under `full-workflow-agent-2` in the isolated remote root.
The full library suite on the same PC passed 221 tests with two
pre-existing ignored tests.

### The same prompt on the baseline and the new executable

On `ssh pc`, Codex received the same hard requirements, destination
settings and media fixture with each executable. The prompt included
the canonical strict filter shape and let the agent arrange its own
tool calls. Both executables used the isolated loopback provider
endpoints. The baseline was built from `136977c`; the newer
executable included the exact-search and watcher fixes in `1a3d3bb`.

| Build | MCP calls | Observable MCP batches | Wall time | Result JSON bytes |
| --- | ---: | ---: | ---: | ---: |
| `136977c` | 19 | 19 | 121.344 s | 33,129 |
| `1a3d3bb` | 8 | 8 | 81.828 s | 11,983 |

Calls and observable batches fell 57.9%, wall time fell 32.6%, and
result JSON fell 63.8%. Both runs returned one user-facing turn. The
new build's agent chose individual file-list and subtitle calls; it
used the two-call route in the separately guided measurement.

The recheck of both event files confirmed two eligible releases
entered the shared-cache check, one confirmed hit, the exact
provider manifest path, one fetched video with matching SHA-256, and
byte-identical Arabic subtitle output with a 1 ms maximum error.
The baseline's initial route audit selected an earlier failed catalog
request. The verifier now reads the successful catalog reply while
still counting every attempt in the timing and call totals. Raw
events are in `before-exact-same-prompt` and
`single-exact-same-prompt` under `full-workflow-agent-2` on the PC.

### Overlap the two independent TorBox reads

The account manifest read and shared-cache check now overlap when an
owned episode is requested and public candidates have usable hashes.
The cache result still determines which public candidates are shown.
The episode evidence is attached after filtering and limiting results.

With 650 ms of controlled latency on each provider read, a Codex pair
on `ssh pc` took 1,375 ms for search with serial reads and 734 ms
with overlapping reads, a 46.6% reduction for that tool call. The
fixture observed overlapping request windows only in the new build.
Full wall time was 56.157 s and 48.532 s. Each run used two calls
and one user-facing turn, selected the same cached episode and
delivered byte-identical video and Arabic subtitle results. This
test controls provider delay. The agent's own timing can still vary
between runs.

Reproduce with `--provider-read-delay-ms 650 --inline-owned-episode
--lean-agent`, paired against the serial and concurrent builds.
The audits are in `single-delay-serial` and `single-delay-parallel`
under the same remote fixture root.

### Reuse the exact target in the owned-episode request

With `d10fc8a`, the agent can reuse its one search target with
`owned_episode_files:true`. The field also accepts the explicit
TorBox episode-filter shape seen in the earlier agent run. A target
spanning multiple episodes still needs an explicit single selection.

In a same-prompt retest with the normal Codex context, the agent used
eight calls and took 82.125 s. It retried a malformed bare range and
a wait above the 20-second limit. It still fetched and synchronized the
correct file. The lean-client retest took 66.484 s and three calls
through `search`, `provider_files` and `download`. Both tests used
the same inputs, selected the verified cached episode, and produced
the same video bytes and Arabic subtitle with 1 ms maximum error.
The client settings differed between those two runs.

The standalone cache check also accepts equivalent candidate indices
and a copied release label. When callers supply a v1 hash beside its
reference, the two must agree. The loopback provider test confirms
that a duplicate identity still produces one lookup, and the
conflict test rejects a mismatched hash before contacting TorBox.
On `ssh pc`, the library suite passed 223 tests with two
pre-existing ignored tests.

### Same request with revision-matched guidance preloaded

The harness can preload the exact `SKILL.md` and `execute-selected.md`
from each build as workspace instructions with `--workflow-skill`.
It records both file hashes and leaves the user prompt's route
unchanged. On `ssh pc`, the `136977c` attempt completed in eight
MCP calls, eight observable batches, and 66.188 seconds. The selected
episode and downloaded bytes verified, and the maximum subtitle cue
error was 1 ms. Codex reported exhausted workspace credits before
the new-build attempt made any tool call. This pair has no measured
speedup. The logs are under `before-revision-skill` and
`single-revision-skill` in the remote fixture root.

### Implemented workflow changes

The table counts distinct changes in the agent path or its runtime.
It includes runtime code and instructions loaded by the agent. The
paired measurements cover combinations of these changes. Individual
wall-time figures are available where listed.

| Items | Change | Revision |
| --- | --- | --- |
| 1–2 | Batch independent MCP reads; wait for progressive search status | `f26cf6d` |
| 3–4 | Wait for the initial search result; project pack files by episode | `861d054` |
| 5 | Wait for a durable execution receipt | `ca70493` |
| 6 | Inspect a uniquely identified episode without a listing call | `40daf5f` |
| 7 | Return one copy of each subtitle candidate | `7a63f2f` |
| 8 | Combine up to twelve reads while bounding concurrency | `b5083d8` |
| 9 | Suppress unchanged partial-search results | `25f599f` |
| 10–11 | Apply stored search preferences inside the search; load detailed skill guidance on demand | `0cda8be` |
| 12 | Share cold subtitle-reference reads | `5f0a98c` |
| 13 | Extract a uniquely tagged subtitle without a listing call | `0542545` |
| 14 | Bind typed results into later batch operations | `3adc589` |
| 15–16 | Reuse static tool definitions; shorten MCP initialization guidance | `e144533` |
| 17 | Coalesce identical batch reads | `27d8f9b` |
| 18 | Prepare chosen subtitles inside a download watcher | `75646dd` |
| 19 | Submit a local download and its completion plan in one call | `8befe90` |
| 20 | Wait on remote receipts within one SSH connection | `96c495b` |
| 21 | Check HTTPS destinations during remote submission | `1d287ce` |
| 22 | Read remote transfer sizes only for the reported progress sample | `219814b` |
| 23 | Return remote completion from the submission connection | `ffff77f` |
| 24 | Reuse a confirmed TorBox manifest during remote handoff | `276c713` |
| 25 | Resolve selected provider file paths in one manifest scan | `aab3859` |
| 26 | Filter an existing cloud manifest by exact episode | `a01070b` |
| 27 | Reuse a complete TorBox account manifest for hash lookup | `3a1ed03` |
| 28 | Overlap link preparation for selected files | `e156731` |
| 29 | Attach a subtitle completion plan to an existing provider file | `b07ce9f` |
| 30 | Return the selected provider file in a completion receipt | `b50c37e` |
| 31 | Reuse completed SSH receipts locally | `1b6329a` |
| 32 | Verify a selected remote file before publishing it | `f33447c` |
| 33 | Deliver a prepared subtitle through the remote download job | `73366c7` |
| 34 | Overlap the owned TorBox lookup with SSH preflight | `197177e` |
| 35 | Project the remote submission manifest onto the selected file | `51005c2` |
| 36 | Project remote status onto that selected file | `aeabad8` |
| 37 | Wait for the pending TorBox coordinator in the download call | `ee91c80` |
| 38 | Check early provider readiness within an explicit wait | `115fa73` |
| 39 | Validate subtitle candidates before contacting the stream provider | `254c7b6` |
| 40 | Compare against a reference in an existing provider file directly | `63f7e8d` |
| 41 | Select the uniquely tagged comparison track in that call | `e32b2d7` |
| 42 | Prepare the explicitly chosen subtitles against a provider file | `3aa90cb` |
| 43 | Reuse reference windows across timing hypotheses | `18f5b88` |
| 44 | Reuse timing scores for identical cue sequences | `9869b90` |
| 45 | Limit subtitle offset voting to feasible cue pairs | `5767cab` |
| 46 | Materialize the one resolved file while validating the manifest | `6a66411` |
| 47 | Accept an exact repeat of the shared subtitle reference path | `0ab6deb` |
| 48 | Accept the search range shape for exact pack file filters | `5c79100` |
| 49 | Attach ready, owned episode file evidence to public search | `fff2f85` |
| 50–52 | Accept a singleton search episode, an exact height such as 1080p, and one compound Blu-ray Remux condition | `d88913b` |
| 53–54 | Accept a matching provider basename and equivalent language tags in the watcher | `1a3d3bb` |
| 55 | Overlap the shared-cache check and the explicitly requested owned-episode read | `daf45bd` |
| 56 | Reuse the exact search target for owned episode evidence and accept equivalent explicit TorBox selectors | `d10fc8a` |
| 57 | Accept equivalent standalone cache candidate records while checking duplicate identities | `b51e099` |
