# Music release evidence

## Source selection

Use MusicBrainz to identify an edition before searching torrents when the edition matters. Its release lookup distinguishes editions by release ID and returns track positions per medium. Catalog data establishes the expected edition and track list. A match still needs evidence from the candidate files. The adapter uses a descriptive User-Agent, spaces MusicBrainz requests within each process, and reports upstream overload through `catalog_busy`. [API](https://musicbrainz.org/doc/MusicBrainz_API) · [Rate limits](https://musicbrainz.org/doc/MusicBrainz_API/Rate_Limiting)

Search the existing music category with artist, album, and edition terms and let the agent select sources. The registry describes adapter capabilities. Runtime results establish actual coverage. For a known open audio release, `archive_item` consumes the Internet Archive item ID, validates the audio metadata and recognized Creative Commons license claim, and returns the listed torrent reference. It does not search the archive or independently verify a license claim. Use the artist's release information as additional evidence. [Artist discography](https://www.nin.com/discography/) · [Creative Commons case study](https://wiki.creativecommons.org/Case_Studies/Nine_Inch_Nails_Ghosts_I-IV) · [Archive item metadata](https://archive.org/metadata/nineinchnails_ghosts_I_IV)

## Checks on the remote PC

One live MCP search for `Nine Inch Nails Ghosts I IV` finished in 1.70 s (wall time from request to response, excluding MCP initialization). The sources returned 19 raw rows and the analyzer marked one eligible. No listed candidate was downloaded.

| Source | Rows | Source elapsed | Observation |
| --- | ---: | ---: | --- |
| BT4G (`bt4gprx`) | 15 | 410 ms | Completed |
| LimeTorrents | 4 | 1,153 ms | Completed |
| SolidTorrents | 0 | 1,605 ms | Completed for this query |
| TorrentDownloads | 0 | 243 ms | HTTP 403 bot challenge |

The MusicBrainz lookup of [this edition](https://musicbrainz.org/release/3af7ec8c-3bf4-4e6d-9bb3-1885d22b2b6a) returned 36 track positions in 255 ms on a successful call. Other attempts encountered upstream HTTP 503, including during search. The Internet Archive metadata request took 974 ms. Listing the archive torrent's files then took 2.40 s and returned 200 audio rows in the result window. Archive derivatives can represent the same recording several times. Use release identity and explicit mapping to choose the intended files.

A generated local FLAC yielded 44,100 Hz and 16-bit via ffprobe in 675 ms. The assessment took 1 ms and identified the missing second track in a controlled two-track case. These timings describe individual observations, not latency guarantees or a tracker ranking.

## Six-album source and TorBox audit

Tested the same six album queries on `ssh pc` against 12 explicitly selected sources. The baseline used up to eight concurrent sources, 25 rows per source, a 10-second per-source deadline, and no cache enrichment. Reviewed titles for plausible artist, album and edition matches, excluding obvious covers, concert videos, individual discs and mixed-album bundles. Track completeness and advertised audio specs were outside this title-level comparison.

| Album | Merged search rows | Plausible candidates | TorBox cached | No cache hit | No checkable hash |
| --- | ---: | ---: | ---: | ---: | ---: |
| Nine Inch Nails — Ghosts I–IV | 30 | 19 | 3 | 16 | 0 |
| Radiohead — In Rainbows | 49 | 31 | 8 | 23 | 0 |
| Daft Punk — Random Access Memories | 58 | 58 | 9 | 43 | 6 |
| Metallica — Master of Puppets | 47 | 38 | 6 | 27 | 5 |
| Joe Hisaishi — Spirited Away soundtrack | 8 | 5 | 1 | 4 | 0 |
| Fairuz — Kifak Inta | 2 | 2 | 0 | 2 | 0 |
| Total | 194 | 153 | 27 | 115 | 11 |

The direct `torbox_cache` batches used the remote PC's configured key and checked 142 candidates through the shared-cache endpoint. The four calls took 496, 308, 277 and 715 ms. The earlier Ghosts I–IV FLAC 24/96 candidate was confirmed cached. The calls generated neither download jobs nor links. [TorBox endpoint](https://api-docs.torbox.app/operations/get_torrent_cached_availability)

| Source | Albums with plausible rows | Plausible rows | Confirmed hits | Hits unique to source |
| --- | ---: | ---: | ---: | ---: |
| BT4G (`bt4gprx`) | 6/6 | 42 | 13 | 5 |
| The Pirate Bay (`piratebay`) | 5/6 | 71 | 17 | 6 |
| LimeTorrents (`limetorrents`) | 5/6 | 63 | 16 | 4 |
| RuTor (`rutor`) | 2/6 | 11 | 0 | 0 |

Source counts overlap where several sources reported the same merged candidate. SolidTorrents, Nyaa.si and GloTorrents contributed no plausible rows in this sample. RockBox and TheRARBG failed with connection errors. Torlock, TorrentDownloads and UIndex returned 403 bot challenges.

A repeat with the three recommended sources and integrated TorBox preference returned all 27 previously confirmed candidates. Median MCP search fell from 3.15 s to 1.00 s, including the cache check in the narrower run. The narrower run returned 11 fewer rows, all from RuTor and none confirmed in TorBox in the baseline. The rounds ran sequentially and network conditions can vary. The generic analyzer also returned `title_contradicts_claims` for some plausible cached releases, including a Radiohead title that explicitly contained In Rainbows. The music skill calls for reviewing that verdict against the original title.

An explicit `mode:"only"` check for Ghosts I–IV returned the three confirmed cached results out of 30 in 1.23 s.

## Assessment boundaries

Use the same edition's per-disc track counts for candidate comparison. The agent supplies each file ID and track position, using inspection facts where available. Exact CD constraints verify the inspected codec, rate, and depth against the provided values. The assessment reports positions with missing evidence and cannot establish whether a FLAC came from the named pressing, a lossy transcode, or an upsample. A single-file album with a cue sheet still needs cue parsing to prove individual positions. This workflow leaves selection and any download with the caller.
