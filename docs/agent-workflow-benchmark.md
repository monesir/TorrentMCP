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
