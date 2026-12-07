# Books and audiobooks

Use `books` with `action:"search"`, `title`, and optional `author` to
compare Open Library works. Pick the work with the user. A work's first
publication year and languages describe the catalog's work, including its
various editions. For a specific edition, use `action:"edition"` and a
checksum-valid ISBN-10 or ISBN-13. An ISBN identifies an edition, so a print
edition's ISBN may differ from an ebook or audiobook edition of the same work.

Search with `category:"books"`, using title, author, and a requested edition,
translation or narrator when known. Use measured source evidence. BT4G
(`bt4gprx`) returned results in the initial ebook and audiobook probes.
Inspect per-source failures and avoid interpreting a blocked source as no
results. Project Gutenberg and LibriVox are options for direct open editions.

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
