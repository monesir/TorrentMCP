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

## Expanded sources for Arabic music, metal, and anime

Reddit threads repeatedly surfaced Metal Tracker and RuTracker for metal and lossless music, and Redacted and Orpheus for membership-based music trackers. A Soulseek thread recommended searching original-script and romanized filename variants and included a report of Arabic recordings. Arabic experimental-music discussions identified artist and label pages on Bandcamp, including Habibi Funk and Lekhfa. These are discovery leads. The tests below checked the actual sources from `ssh pc`. [Metal discussion](https://www.reddit.com/r/Piracy/comments/1ld4i00) · [Trackers discussion](https://www.reddit.com/r/trackers/comments/1rc9x3y/which_general_trackers_have_good_amount_of/) · [Soulseek discussion](https://www.reddit.com/r/Soulseek/comments/1wa7zwf/any_advice_on_finding_nonenglish_music/) · [Arabic experimental music](https://www.reddit.com/r/experimentalmusic/comments/1n7rflr/arabic_experimental_music/)

### Torrent sources

- Compared the default three sources and ten additional registered sources with seven title queries, including Arabic-script and romanized versions of Fairuz and Umm Kulthum. BT4G returned two plausible Kifak Inta candidates and six Tamally Maak rows, including one single-track candidate. Kickass reproduced one Fairuz hash. The Arabic-script Pirate Bay searches returned the same 12 unrelated rows and yielded no Arabic match. None of the additional registered sources supplied a new corroborated Arabic hash. RuTor supplied five plausible Master of Puppets results, but the references did not yield a usable magnet hash in this check.
- Knaben's documented Audio search returned HTTP 200 for all seven requests. Its one Arabic hit, Tamally Maak, duplicated a baseline hash. The remaining Arabic queries returned zero. Its Metallica query returned audio and video candidates from Pirate Bay origins. [Knaben API](https://knaben.org/api/v1/)
- Direct TorBox lookup confirmed eight distinct hashes from the Fairuz and Amr Diab rows as uncached, including the duplicate from Knaben, in 474 ms. This was a read-only lookup. [TorBox endpoint](https://api-docs.torbox.app/operations/get_torrent_cached_availability)
- Metal Tracker's public search returned nine Myrath releases in 1.67 s, two Scarab discographies in 1.52 s, and five Master of Puppets title results in 1.55 s. The last set included covers and a DVD. The two selected detail pages exposed release information and a download action requiring login, with no public magnet in those pages. Treat it as a specialist finder until authenticated torrent retrieval is verified. [Myrath edition](https://en.metal-tracker.com/torrents/263292.html) · [Scarab discography](https://en.metal-tracker.com/torrents/290288.html)
- Nyaa returned 12 rows each for Kessoku Band and 結束バンド, including audio rows absent from BT4G's returned page. On Joe Hisaishi's Spirited Away query, its one row was a suite already returned by BT4G. This supports targeted use for Japanese anime music.
- RuTracker and 1337x returned HTTP 403 from the remote PC, and RockBox failed via the existing adapter. Redacted and Orpheus served public entry pages. Their internal searches and downloads were not tested. Soulseek runs a separate file-sharing protocol with login. No command or service for Soulseek, Nicotine+, or slskd was found on the remote PC, so no network search was performed. [Nicotine+ protocol reference](https://nicotine-plus.org/doc/SLSKPROTOCOL.html)

### Arabic catalog and archive sources

- Apple's Saudi iTunes Search API found matching releases for Fairuz's Kifak Inta, Amr Diab's Tamally Maak and 47SOUL's Balfron Promise. Initial API requests took 334–482 ms. The tested Umm Kulthum query variants returned other recordings, a cover or a remix, so the original performance remained unverified there. Use the catalog for official names, artist identity and edition metadata. [Apple API](https://performance-partners.apple.com/search-api)
- Internet Archive audio title search returned 2 Fairuz items labelled as lyric-video derivatives, 10 Enta Omri candidates including concert uploads and remixes, 11 Tamally Maak candidates including album uploads, and no Balfron Promise. Search took 0.82–1.46 s in the follow-up. These uploads and their rights labels need provenance review before offering any transfer. [Archive metadata API](https://archive.org/developers/md-read.html)
- AMAR's public artist page returned HTTP 200 in 2.63 s, with Yūsuf al-Manyalāwī's Arabic and transliterated names and the historical Dawr Daa el-Adhoul entry. IRAB's public archive page returned HTTP 200 with Arabic-heritage artist markers; programmatic catalog search was not verified. NC State's Collection of 20th Century Arab Music guide returned HTTP 200 in 1.41 s and is useful for collection-level research. [AMAR](https://www.amar-foundation.org/artists/yusuf-al-manyalawi/) · [IRAB](https://www.irabmusic.org/en) · [NC State](https://www.lib.ncsu.edu/findingaids/gr0003)
- Anghami lists Umm Kulthum's Enta Omri, Qobuz has a Fairuz Kifak Inta edition, and Sama3y indexes Enta Omri in its Umm Kulthum archive. All three exact pages returned HTTP 403 from the remote PC. Bandcamp served a client challenge to the remote client even though the public 47SOUL release page documents its tracklist and offered format. [Anghami](https://play.anghami.com/song/8776808) · [Qobuz](https://www.qobuz.com/ie-en/album/kifak-inta-fairuz/0060254729836) · [Sama3y](https://www.sama3y.net/forum/archive/index.php/t-43423.html) · [47SOUL on Bandcamp](https://47soul.bandcamp.com/album/balfron-promise)

The best near-term additions from this evidence are iTunes for Arabic catalog identity and selective specialist routing for anime and metal. The Arabic torrent default still favors BT4G in this sample. Use both Arabic and catalog-derived alternate spellings, preserve candidate provenance, and keep archive, store, torrent and Soulseek access distinct.

## Downloadable catalog expansion

The initial expansion at `332799c` verified 318 distinct catalogs, with eight covering Arabic recordings or music by artists from the region. The total comprises 308 separately maintained Scene.org group catalogs, six Internet Archive catalogs, Wikimedia Commons Arabic Songs, NC State's Angele Hobeiche–Kmeid–Ellis collection, Open Music Archive, and Incompetech. A mirror or a duplicated file does not increase the count. The Scene.org groups share one archive and one implementation. [Scene.org group directory](https://files.scene.org/browse/music/groups/) · [Scene.org publishing and download FAQ](https://files.scene.org/faq/)

The bulk audit on `ssh pc` selected one published audio file or music package per group and downloaded it via the standard TorrentX HTTPS download tool with Aria2. Each selected file had the expected length, no unfinished transfer marker, and a SHA-256 record. For packages, the audit read an audio member without running any package content, then used ffprobe to verify the audio. The first pass verified 295 groups. A second pass that checked deeper directories and more archive formats brought the verified total to 308 groups. The registry import rejects duplicate catalog IDs, normalized labels and verified sample payloads.

Arabic coverage includes early Arabic recordings, modern regional electronic and experimental releases, metal, and Moroccan Arab-Andalusian concerts. The CompMusic contributor metadata links 157 distinct recordings to exact Internet Archive IDs. TorrentX searches these by Arabic title, transliteration, and nawba. The registry's sample, *Darj al-Istihlal* by the Brihi Orchestra, completed as a 31,895,188-byte Vorbis file matching the publisher-hosted manifest's SHA-1. The broader CompMusic corpus describes 164 concert recordings and more than 125 hours. Only the 157 individually mapped recordings are indexed in TorrentX. [CompMusic recording metadata](https://zenodo.org/records/1299215) · [Corpus and license](https://zenodo.org/records/1291776)

The genre coverage includes early jazz, blues, folk and country from Open Music Archive, and film music, classical, rock, reggae and other instrumental genres from Incompetech. One exact download from each passed ffprobe on `ssh pc`. These are published recording catalogs with item-specific usage terms. [Open Music Archive](https://www.openmusicarchive.org/) · [Incompetech catalog and license](https://incompetech.com/agent-section/)

Internet Archive's per-item metadata and audio download worked for the CompMusic sample, but its network search was intermittent during the broader audit. The final count exceeds 300 even when excluding the six Archive-backed catalogs. FMA redirected the tested Arabic track download to login, and ccMixter's search returned Arabic-tagged tracks but their media URLs returned HTTP 403 from the remote PC. Those two services were excluded from the downloadable count.

## Independent Arabic sources follow-up

NC State's Collection of 20th Century Arab Music (Omeka collection 31) joins the separately maintained Angele Hobeiche–Kmeid–Ellis collection (127). The adapter examines the whole available metadata batch for these two small collections, pages the eligible records, and checks only public Arabic sound items with a collection rights statement. Each page resolves at most five sets of attachments concurrently. The rights notice is specific to each item. The original 20th-century archive inventory reports 17 records and the Ellis inventory reports 32, including records that fail the language, type, or rights checks. [Collection access terms](https://www.lib.ncsu.edu/findingaids/gr0003) · [Collection metadata](https://lebanesestudies.omeka.chass.ncsu.edu/api/collections/31) · [America Ya Hilwa](https://lebanesestudies.omeka.chass.ncsu.edu/items/show/847)

The remote MCP check listed 319 catalogs, including 9 with Arabic or regional coverage. It paged 14 downloadable records from collection 31 and 31 from collection 127, without repeated item IDs within either collection. TorrentX downloaded America Ya Hilwa (2,322,598 bytes) and Cheikh Farid Sandyouni (8,892,464 bytes), matched the recorded SHA-256 values, and ffprobe recognized both as MP3. On the same build, 13 music unit tests and 12 MCP tests passed.

Coverage of contemporary Arabic vocals still needs a reliable download source. Mideast Tunes is an editorial lead for independent music; its site timed out on the remote PC. Audius returned candidates for Arabic rap and mahraganat, but the sampled results reported that downloading was disabled. The Jamendo test client reported a suspended application. AMAR's public Rawdat al-Balabel RSS listed 229 enclosures, but three tested deliveries returned HTTP 403 from the remote PC. These services did not increase the verified catalog count. [Mideast Tunes](https://majal.org/mideast-tunes/) · [Audius API](https://docs.audius.co/api/) · [Jamendo authentication](https://developer.jamendo.com/v3.0/authentication) · [AMAR download offering](https://www.amar-foundation.org/podcasting/)

## Assessment boundaries

Use the same edition's per-disc track counts for candidate comparison. The agent supplies each file ID and track position, using inspection facts where available. Exact CD constraints verify the inspected codec, rate, and depth against the provided values. The assessment reports positions with missing evidence and cannot establish whether a FLAC came from the named pressing, a lossy transcode, or an upsample. A single-file album with a cue sheet still needs cue parsing to prove individual positions. This workflow leaves selection and any download with the caller.
