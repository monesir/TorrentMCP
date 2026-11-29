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
