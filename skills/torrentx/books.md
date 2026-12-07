# Books and audiobooks

Use `books` with `action:"search"`, `title`, and optional `author` to
compare Open Library works. Pick the work with the user. A work's first
publication year and languages describe the catalog's work, including its
various editions. For a specific edition, use `action:"edition"` and a
checksum-valid ISBN-10 or ISBN-13. An ISBN identifies an edition, so a print
edition's ISBN may differ from an ebook or audiobook edition of the same work.

For mixed-script names, pass `title_aliases` and `author_aliases` with up to four
known spellings each in the same Open Library call. For example:

`{"action":"search","title":"الأيام","author":"طه حسين","title_aliases":["Al Ayyam"],"author_aliases":["Taha Husayn"]}`

The title and author variants go into one catalog query. Works found by
title alone remain visible with `author_match:"unverified"`. A
`matched` byline means one supplied spelling matches a catalog name.
For a translation, put the original name in `title`, add the localized
title if known, and specify the requested edition language separately:

`{"action":"search","title":"The Little Prince","title_aliases":["الأمير الصغير"],"language":"ara"}`

With `language`, Open Library requires an edition in that three-letter
catalog language. `matching_editions` contains edition records whose
returned metadata lists that language. A matching catalog record identifies
the edition and its language, while file availability and text inspection
are separate checks. Aliases and the language filter also work with the Arabic search mode below.

Search with `category:"books"`, using title, author, and a requested edition,
translation or narrator when known. Use measured source evidence. BT4G
(`bt4gprx`) returned results in the initial ebook and audiobook probes.
Inspect per-source failures and avoid interpreting a blocked source as no
results.

For direct open editions, call the same tool with a source:
- `{"action":"search","source":"gutenberg","title":"Pride and Prejudice","author":"Jane Austen"}`
  returns Gutenberg editions with catalog pages and a reusable `text_reference`.
- `{"action":"search","source":"librivox","title":"Pride and Prejudice","author":"Jane Austen"}`
  returns recordings with known duration, section count, and available audio
  archive and text-source links. Author filtering applies to the first 50
  upstream records for the title.

## Arabic book and audiobook sources (570 verified sources)

TorrentX ships an embedded catalog of **570 live-verified Arabic book,
academic publication, and audiobook sources** (`resources/arabic_book_sources.json`)
spanning **34 genres and categories** (literature, novels, poetry, history,
biography, philosophy, psychology, sociology, Quran & tafsir, hadith, fiqh,
aqeedah, seerah, heritage & manuscripts, science, medicine, engineering,
computer science, economics & business, politics & law, education, Arabic
language & dictionaries, children & YA, arts & architecture, geography &
travel, self-development, encyclopedias, academic theses, periodicals,
translated classics, agriculture & environment, and audiobooks) across **12
live drivers** (`archive_collection`, `archive_query`, `islamhouse`,
`islamhouse_category`, `wikisource_ar`, `openalex_ar`, `doaj_ar`, `zenodo_ar`,
`turath`, `open_library_ar`, `gutenberg_ar`, `librivox_ar`).

- Browse or filter available Arabic sources and categories:
  `{"action":"list_sources","category":"novels","format":"pdf","limit":20}`
  or `{"action":"list_sources","query":"القرآن"}`
- Search across the default Arabic sources in one call:
  `{"action":"search","source":"arabic","title":"الأيام","author":"طه حسين"}`
  The response labels title, author and part-number evidence when available.
- Search a translated edition by its original title and required language:
  `{"action":"search","source":"arabic","title":"The Little Prince","title_aliases":["الأمير الصغير"],"language":"ara"}`
  Results need language evidence in the returned item or edition metadata.
- Search within a specific genre/category:
  `{"action":"search","source":"arabic","title":"الطب","category":"medicine","limit":12}`
- Search specific source IDs (up to 8 in parallel):
  `{"action":"search","source":"arabic","title":"كليلة ودمنة","arabic_sources":["wikisource_ar","ia_col_ketabpedia","ia_arabic_books"]}`
- Select a result and call its `resolve_download` request when available:
  `{"action":"resolve_download","source_id":"wikisource_ar","identifier":"كليلة ودمنة (الأميرية، 1937)"}`.
  `download_candidates` are publisher claims. The resolver checks a bounded
  file prefix from supported download hosts and returns verified files in
  `files`. Use a verified file's `url` with
  `download` as `reference:{"kind":"https","uri":"..."}`.
  Publisher links outside the supported hosts remain candidates.

When you have a candidate torrent, request `torrent_files` with
`book_filter:{"formats":["epub","pdf"]}`. Use `["audiobook"]` to list audio
files separately. File formats in this list are extension claims. Supplying
`isbn` retains checksum-valid matching filename claims and reports how many
files lack a claim or carry a different one. Omit the ISBN filter to inspect
such files. Choose an exact file ID. EPUB/PDF are supported by exact Windows
torrent downloads and explicit provider manifest paths.

For a selected local file use `books` with `action:"inspect"` and an
absolute path. EPUB inspection reads the package metadata and counts spine
entries without unpacking or rendering the text. The PDF probe checks the
header and trailer marker. It does not determine page count or searchable
text. Use `inspect_media` for actual audiobook codec, duration and stream
metadata. Confirm the edition, narrator and abridgment where evidence permits.
Metadata or a matching extension cannot establish completeness.

## Compare text

Call `books` after choosing a local EPUB and the appropriate reference edition:

- Local EPUB or UTF-8 TXT:
  `{"action":"compare_text","path":"C:/Books/candidate.epub","reference":{"kind":"local","path":"C:/Books/reference.txt"}}`
- Official Gutenberg EPUB by a selected catalog ID:
  `{"action":"compare_text","path":"C:/Books/candidate.epub","reference":{"kind":"gutenberg","id":1342}}`

The tool reads text in EPUB linear spine order and normalizes Unicode
composition, whitespace, soft hyphens, and curly quotes. It reports exact
normalized equality, containment in either direction, or differences.
Token counts and common starts/ends help qualify the result. Front matter,
footnotes, translated wording, and extra sections can change the verdict.
Equality establishes a match to the chosen reference's extracted text.
Edition authenticity, completeness relative to a print original, images,
and page layout require their own evidence.
