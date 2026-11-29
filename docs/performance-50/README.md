# TorrentX performance measurements

The fork starts at `007ed0f`. Build the same example with
`cargo build --release --locked --example perf_release_analysis` at the
before and after revisions. Save each executable separately. Run
`scripts/benchmark-local-performance.py --before BEFORE --after AFTER --output OUTPUT`
on the same host. It alternates the two builds across six pairs and verifies
the complete serialized report digest in each mode. Sample timings exclude
fixture preparation and serialization. These measurements cover CPU time
in local workloads without source or provider network traffic.

| Workload | Before | After | Reduction | Output |
| --- | ---: | ---: | ---: | --- |
| Reuse normalized title and aliases, 1,200 candidates with strict filters | 32.02 ms | 25.12 ms | 21.5% | Same full report, 110 rows |
| Same change, without strict filters | 22.95 ms | 17.01 ms | 25.9% | Same full report, 1,200 rows |

Each mode has 72 observations per binary, measured on `ssh pc`. Raw timings
and output digests are in `title-prefixes.json`. The two modes above verify
one optimization.
