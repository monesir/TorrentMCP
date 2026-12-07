# Book discovery and verification

- Open Library's [Search API](https://openlibrary.org/dev/docs/api/search)
  distinguishes works from editions. Work-level language and first publication
  year describe the work record, while ISBNs resolve an edition. The
  [Books API](https://openlibrary.org/dev/docs/api/books) documents ISBN and
  edition identifiers. The app compares a returned edition's validated ISBNs
  with the requested ISBN.
- The [EPUB 3.3 specification](https://www.w3.org/TR/epub-33/) defines OCF
  `mimetype`, `META-INF/container.xml`, the OPF package and the reading-order
  spine. The probe reads only these metadata entries with size limits. A spine
  count is a declared reading order, not an integrity check of all chapters.
- [Project Gutenberg catalogs](https://www.gutenberg.org/ebooks/offline_catalogs)
  provide machine-readable discovery for its editions.
  [LibriVox](https://librivox.org/pages/about-librivox/) provides public-domain
  recordings in the US. Release titles claiming LibriVox are unverified.

## Tracker baseline

The existing TorrentX build at `8ab59ec` ran two illustrative public-domain
queries on `ssh pc`, with 10 seconds per source and up to 20 rows per source.
Totals are unverified candidates. Timing is elapsed CLI wall time, including
process startup, source fetching and response rendering.

| Query | Wall time | Completed sources | Unavailable sources |
| --- | ---: | --- | --- |
| Pride and Prejudice Jane Austen | 1,293 ms | BT4G `bt4gprx` 13, SolidTorrents 0 | Torlock and TorrentDownloads HTTP 403 |
| Pride and Prejudice LibriVox | 1,548 ms | BT4G `bt4gprx` 15 | Audiobook Bay HTTP 425, TorrentDownloads HTTP 403 |

The raw reports are on `ssh pc` in
`D:/CodexRemoteBuilds/TorrentXBooks-source-research`. These two probes do
not establish general source coverage, author/edition matches, or cache
availability. The new book workflow keeps source choice explicit.

## Workflow verification

On `ssh pc`, the native MCP tool resolved the work and an ISBN-10 query
for its exact edition in 927 ms and 1,182 ms respectively, including MCP
startup. This was one live request per action, not a latency benchmark.

The controlled `scripts/verify-torrent-workflow.py --books` run used a
mixed torrent with an EPUB and video files. It verified filtering by format
and filename ISBN, selecting by torrent file ID, byte-identical download
after MCP restart, EPUB package inspection, and refusal to overwrite or
accept a different torrent hash. The seeder shut down. The test did not
exercise a paid provider's live download path.
