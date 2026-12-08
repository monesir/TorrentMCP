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


## Open edition integration

The Gutenberg source makes a single search request to the documented
[OPDS catalog](https://www.gutenberg.org/ebooks/offline_catalogs#opds).
When a comparison explicitly selects a Gutenberg ID, the tool reads the
item's acquisition links and picks the smallest bounded official EPUB.
This handles entries that provide an older no-images EPUB but no EPUB3
no-images edition. Gutenberg plans to retire its XML feed in 2027.

The LibriVox source uses the
[official audiobook API](https://librivox.org/api/info). The slash before
the query and a title-only upstream query worked on `ssh pc`. A combined
title and author request returned HTTP 500 in the initial probe. The tool
filters returned author names locally and keeps a bounded search window.


In a live MCP check on `ssh pc`, Gutenberg returned `Pride and Prejudice`
edition 1342 and LibriVox returned recording 253 for Jane Austen.
Comparing a locally saved EPUB with the explicitly selected official
Gutenberg EPUB matched all 130,185 whitespace-separated tokens after
normalization. The controlled checks distinguished a text edit, a
contained excerpt, and an invalid path in the EPUB manifest.

## Arabic book sources integration (570 live-verified sources)

Live discovery, forensic auditing, and count verification on `ssh pc` (`D:/CodexRemoteBuilds/TorrentXArabicSources-20261207`)
probed major Arabic book libraries and open-access APIs and built an embedded
registry (`resources/arabic_book_sources.json`) of **570 active, audited Arabic
book, publication, and audiobook sources** spanning **34 distinct categories**:

| Driver | Source count | Live-verified backing / direct download mechanism |
| --- | ---: | --- |
| `islamhouse_category` | 165 | Official IslamHouse Arabic category tree (`api3.islamhouse.com`) returning direct `https://d1.islamhouse.com/data/...` PDF/EPUB/MP3 downloads |
| `wikisource_ar` | 121 | Arabic Wikisource (`ar.wikisource.org`) general search + 120 verified literary/poetic/heritage categories (>=20 pages each, maintenance categories excluded) with direct EPUB/PDF export via `ws-export.wmcloud.org` |
| `openalex_ar` | 109 | OpenAlex Arabic Open-Access Books (13,109 total works) across 25 academic fields and 83 subfields (>=10 books each) with verified `best_oa_location.pdf_url` links |
| `archive_collection` | 81 | Curated Internet Archive Arabic collections (>=10 verified Arabic items, or >=50 for library favorites; internal/non-book/music/radio/video collections excluded; Arabic language enforced on multilingual libraries) with direct file resolution via `/metadata/{id}/files` -> `https://archive.org/download/{id}/{file}` |
| `archive_query` | 44 | Internet Archive full Arabic texts (776,283 items), Arabic audio (103,924 items), and 42 genre mega-channels covering novels, mystery/sci-fi, short stories, translated classics, poetry, history, philosophy, science, medicine, engineering, CS/AI, economics, law, children, comics, dictionaries, self-development, theses, magazines, agriculture, and audiobooks |
| `doaj_ar` | 40 | Directory of Open Access Journals (`doaj.org/api/search/`) — 247,369 Arabic open-access publications + 39 live-verified Arabic journals (>=20 real Arabic articles each, exact live counts) returning direct HTTPS fulltext links |
| `islamhouse` | 5 | Official IslamHouse top-level Arabic sections: Books (5,135), Audiobooks (3,841), Articles (1,673), Fatwas (482), Quran (163) |
| `zenodo_ar` | 1 | Zenodo open-access Arabic publications/books with direct file download links |
| `turath` | 1 | Turath / Al-Maktaba Al-Shamela Arabic heritage API (`api.turath.io`) with live book title & metadata resolution |
| `open_library_ar` | 1 | Open Library Arabic editions (`language:ara`) |
| `gutenberg_ar` | 1 | Project Gutenberg Arabic OPDS catalog (`l.ar`) |
| `librivox_ar` | 1 | LibriVox Arabic audiobook catalog |

Platforms that returned HTTP 403 / DNS / connection reset on `ssh pc` during
live probing (`hindawi.org` 403, `al-maktaba.org` 403, `directory.doabooks.org` 403,
`library.oapen.org` 403, `loc.gov` 403, `qdl.qa` 403, `hathitrust.org` 403,
`foulabook.com` DNS error, `noor-book.com` DNS error, `kotobati.com` reset)
were intentionally excluded from the active catalog rather than shipping broken
or blocked endpoints.


## NYU Arabic Collections Online and Wikisource editions

[NYU's DLTS API](https://sites.dlib.nyu.edu/viewer/api/v1/) searches the
`aco` collection by the primary or an alternate title. Edition details
supply the catalog language, author and page count. The resolver reads the
selected edition's IIIF `rendering` links, requires the matching NYU item
directory, and probes the PDF header without downloading the whole file.
The [ACO catalog](https://aco.dlib.nyu.edu/) reports 17,698 volumes.

A Wikisource page is matched with its linked Wikidata edition. With a language
filter we use the edition's [language of work or name property](https://www.wikidata.org/wiki/Property:P407);
the site interface language alone does not establish the edition language.
Subpages can inherit that edition language and remain identified as chapters.
