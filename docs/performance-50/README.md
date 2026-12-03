# TorrentX performance measurements

The fork starts at `007ed0f`. Build the same example with
`cargo build --release --locked --example perf_release_analysis` at the
before and after revisions. Save each executable separately. Run
`scripts/benchmark-local-performance.py --before BEFORE --after AFTER --output OUTPUT`
on the same host. It alternates the two builds across six pairs and verifies
the complete serialized report digest in each mode. Sample timings exclude
fixture preparation and serialization. The durations are wall-clock measurements
of local workloads without source or provider network traffic.

| Workload | Before | After | Reduction | Output |
| --- | ---: | ---: | ---: | --- |
| Reuse normalized title and aliases, 1,200 candidates with strict filters | 32.02 ms | 25.12 ms | 21.5% | Same full report, 110 rows |
| Same change, without strict filters | 22.95 ms | 17.01 ms | 25.9% | Same full report, 1,200 rows |

Each mode has 72 observations per binary, measured on `ssh pc`. Raw timings
and output digests are in `title-prefixes.json`. The two modes above verify
one optimization.


The catalog example uses 9,600 synthetic entries. Run the same harness
with `--modes median media_kind` after building `perf_torrent_catalog`.

| Workload | Before | After | Reduction | Output |
| --- | ---: | ---: | ---: | --- |
| Select one median-sized episode | 0.0760 ms | 0.0212 ms | 72.0% | Same selected file ID |
| Classify media type across the catalog | 0.2958 ms | 0.0663 ms | 77.6% | Same media type for every entry |

Durations are medians on `ssh pc`. Raw timings and digests are in `catalog.json`.


The ASCII case-folding change was compared against the prepared-alias build
using a fresh alternating run. Strict analysis improved from 21.49 to
18.47 ms (14.0%). Unrestricted analysis improved from 16.45 to 13.49 ms
(18.0%). Both report digests matched. Raw evidence is in `ascii-fold.json`.


Indexing episode presence within the requested range reduced the coverage
check from 2.0375 to 1.6531 ms on `ssh pc` (18.9%). The fixture checks episodes
1–9,999 against 3,600 video files. The complete coverage digest matched.
Reproduce with `perf_torrent_catalog` and `--modes coverage`. Raw timings and
digest are in `episode-coverage.json`.


A shared scan for release format and source provenance was rejected after
paired measurements (1.4% strict and 2.7% unrestricted on the local analysis
fixture, with no end-to-end search gain established). See `source-tags.json`.


Precomputing seeders for result ranking was rejected. On replay with 20
synthetic sources, 400 merged rows took 4.424 ms before and 4.431 ms after.
On one source it regressed from 0.199 to 0.215 ms. Full output digests matched.
The fixture is `perf_search_engine` and the evidence is `engine-ranked.json`.


Reusing the title-prefix decision from metadata extraction eliminated a second
tokenization and match for each observed title. In a fresh pairing against
the ASCII-folding build, strict analysis went from 19.13 to 17.06 ms
(10.8%) and unrestricted analysis went from 13.65 to 12.64 ms (7.4%).
Full output digests matched. Raw runs are in `reuse-title-match.json`.


Escaping Markdown cells in one pass reduced rendering 1,500 results from
4.45 to 1.72 ms (61.4%) for plain titles and from 9.90 to 2.20 ms (77.8%) for
titles with characters requiring escapes. Full output digests matched.
Reproduce with `perf_markdown_report` and `--modes simple escaped`. See
`markdown-escape.json`.


Replacing sparse hash-based timing votes with a bounded histogram reduced
subtitle matching from 5.52 to 2.83 ms for a constant offset (48.7%) and from
5.58 to 2.84 ms for FPS drift (49.2%). The entire report matched and the
fixture asserted the expected verdicts. Reproduce with `perf_subtitle_match`
and `--modes offset drift`. See `subtitle-votes.json`.


Initial MCP instructions fell from 1,177 to 442 tokens with `o200k_base`
(62.45%) and from 1,174 to 443 with `cl100k_base` (62.27%), measured with
tiktoken 0.12.0 on `ssh pc`. Counts cover the existing initialization
instruction text once and exclude tool schemas, results, and client overhead.
The edit changes instructions only, preserving tool definitions and data
contracts. These are reference tokenizers. See `mcp-instructions-tokens.json`.


A compact search response with 125 fixed releases fell from 21,702 to 18,039
tokens (16.88%, `o200k_base`) by omitting a copy of the exact lowercase v1 hash
already present in the magnet. Reconstructing that field from the preserved
`xt` made both parsed reports identical. The measured case retained all rows,
trackers, cache states, preferences and constraints. Separately verified that
mixed, conflicting and unmatched identities retain the supplied field. The
full view is unchanged. See `search-reference-tokens.json`.


Reusing the clipped reference and its duration for all offset candidates
lowered the constant-offset fixture from 2.808 to 2.479 ms (11.7%) and FPS
drift from 2.795 to 2.492 ms (10.8%). Each complete output digest matched.
The baseline includes the histogram change. See `subtitle-clipped.json`.


Compacting a 10,000-file catalog in one pass reduced MCP file-list preparation
from 0.771 to 0.466 ms (39.5%) and the count-only inspection view from 0.650
to 0.344 ms (47.0%). Both complete response digests matched. Reproduce using
two release library test binaries and `--rust-test bench_catalog_compaction
--mode-env TORRENTX_CATALOG_BENCH --modes listing inspection`. See
`catalog-mcp.json`.
