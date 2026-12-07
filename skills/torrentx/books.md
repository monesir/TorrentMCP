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
are separate checks. Aliases and the language filter apply to Open Library.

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
