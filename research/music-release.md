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

## Assessment boundaries

Use the same edition's per-disc track counts for candidate comparison. The agent supplies each file ID and track position, using inspection facts where available. Exact CD constraints verify the inspected codec, rate, and depth against the provided values. The assessment reports positions with missing evidence and cannot establish whether a FLAC came from the named pressing, a lossy transcode, or an upsample. A single-file album with a cue sheet still needs cue parsing to prove individual positions. This workflow leaves selection and any download with the caller.
