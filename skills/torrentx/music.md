# Music

Read this before searching for an album, a discography or a single. Music is audio only, so most of the request fields made for video do not apply.

## 1. Research the release on the web

Call `music_release` with `action:"search"`, `artist`, `album`, and optionally the edition `year`. Pick an exact `release_id` and call `action:"details"` for the media, track positions, date, label and barcode that MusicBrainz reports. Similar results can represent distinct editions. Recordings can be shared across them.

- **Artist and album title, and the year.** Albums are re-released: an original pressing, remasters, deluxe editions with extra tracks, anniversary editions. Find which one the user means, and its track count.
- **Formats it was published in:** CD (16-bit, 44.1 kHz), hi-res digital (24-bit, 48 to 192 kHz), vinyl. If only a CD edition is documented, a 24-bit file by itself does not establish a higher-resolution master.

## 2. Kinds of release

| Kind | Name signs | Notes |
| --- | --- | --- |
| Lossless CD rip | `FLAC`, `16bit`, `44.1kHz`, `CD`, `Log`, `Cue` | A log and cue are evidence to review, not proof of a correct rip. |
| Hi-res | `24bit`, `24-96`, `24-192`, `WEB`, `Hi-Res` | A claimed hi-res edition. Cross-check it against a catalog. |
| Vinyl rip | `Vinyl`, `LP`, `24-96` | Recorded from a record; the resolution is the recording's, not the music's. |
| Lossy | `MP3 320`, `V0`, `AAC`, `OGG` | Smaller; good enough for most listening. |
| Discography | `Discography`, `Complete`, year ranges | Many albums in one torrent, often mixed formats. |

Bigger is not better here either. Extra bits do not restore information missing from the source. A lossless file made from an MP3 (a "fake FLAC") is lossless in name only. Choose the format the user asked for, at the edition they asked for.

## 3. What inspection shows

`find` and `inspect_torrent` inspect an audio file when the torrent has no video. The verified streams give `codec`, `sample_rate_hz`, `sample_bit_depth` (lossless codecs only), `channels`, and the overall bitrate.

- Codec and sample depth confirm FLAC versus MP3, and 16-bit versus 24-bit.
- Inspection cannot detect a lossless file transcoded from a lossy source, or an upsampled one. Say so when the user cares about true lossless or hi-res.
- A probe verifies the sampled track only. A discography can mix formats between albums: inspect a few files with `sample_files` or chosen `file_ids`.

## 4. From the research to the request

- For downloadable catalog releases, call `music_release` with `{"action":"catalogs","arabic_only":true}` to start with sources that have documented Arabic or Arab-region coverage. Remove `arabic_only` for all languages, optionally specify a returned `genre`, and use `next_offset` for more sources. Each source may cover additional languages and genres.
- Call `catalog_search` with a chosen `source_id` and optional `query`. For an Internet Archive result, call `archive_files` with its `identifier` and `source_id` to obtain exact audio references. For the other catalogs, use the exact HTTPS file reference returned in the result row or its file list. Review the source's rights and use `download` with the chosen reference and `download.service:"none"` when the user requests the transfer. A Scene music archive is a compressed package whose audio may need a tracker-module player.
- A `partial` catalog result can include a previously verified sample when live search is unavailable. Its recorded size and hash describe that sample at verification time.
- For Moroccan Arab-Andalusian recordings, query `arabandalusian` by Arabic title, transliteration, or nawba. Follow `next_offset` to browse the CompMusic index, then resolve the selected recording with `archive_files` and the same `source_id`.
- For old Arabic 78 RPM recordings, try `arabic-national-jukebox` (Library of Congress recordings mirrored by Hessel) and `arabic-collector-78s` (selected collector uploads). Browse with `next_offset`, or search by title or artist. Keep similarly named takes and disc sides separate, and pass the same `source_id` to `archive_files` to resolve the selected recording.
- For the NC State historical Arabic collections, use `ncstate-arab-music` for the 20th Century Arab Music collection or `ncstate-lebanese-78` for the Angele Hobeiche-Kmeid-Ellis collection. Follow `next_offset` on each result; the candidate count describes item metadata before checking for downloadable audio. Review the item rights and credit the source.

- `search.query`: artist and album, with the year or edition when it matters: `Pink Floyd The Dark Side of the Moon 2023 Remaster`. Use `category: "music"`.
- `analysis.target.title`: the album title; `year` for the edition's year.
- Leave out the video fields (`resolutions`, `codecs`, `formats`); they describe film releases.
- If the user names sources, use those. Otherwise start with the available `bt4gprx`, `piratebay`, and `limetorrents` together. Expand to `rutor` if you still need a match or another pressing. For a known open release, `music_release` with `action:"archive_item"` can resolve an Internet Archive audio item with a listed torrent and a recognized Creative Commons license claim.
- Search with `cache:{"service":"torbox","mode":"prefer"}`. Check artist, album, and any required edition or audio constraints first, then lead with confirmed TorBox hits among the matching candidates. Use `mode:"only"` when the user explicitly wants cached releases only. If a promising candidate lacks a verdict, pass its exact reference to `torbox_cache` when possible. An unavailable check is unverified. If there is no confirmed cached match and the user allows uncached results, present the best matching alternatives with their cache status.
- If the general analyzer reports `title_contradicts_claims` for a recognizable album title, review the original title and edition before discarding it. Use `view:"full"` and raise the result limit if the compact view hides plausible matches. An album, its live recording, a cover, and a discography can share title words. Choose based on the evidence.
- Use `torrent_files` to list files, and choose IDs explicitly. For a complete album, match the edition on all discs before requesting any file transfer. A discography can contain other editions, and one FLAC with `.cue` can contain multiple tracks. A matching count alone does not establish coverage.
- Call `music_release` with `action:"assess"`, the catalog `files`, `expected_tracks_per_disc`, and your `selected_tracks` (each `file_id`, `disc`, `track`). A missing mapping is reported as unmapped. For sampled tracks copy known values from inspection into `audio` (`codec`, `sample_rate_hz`, and the `sample_bit_depth.value`). Compare against `requirements`, for example `{"codec":"flac","min_sample_rate_hz":44100,"min_sample_bit_depth":16}`. Unknown measurements do not count as matches. For exact CD audio use `{"codec":"flac","sample_rate_hz":44100,"sample_bit_depth":16}`. Use either the exact or minimum field for each property.
