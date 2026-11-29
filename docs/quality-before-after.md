# TorrentX functional quality comparison

Baseline: commit 007ed0f. The baseline library suite reported 191 passed and 2 ignored. Run the regressions with `cargo test --lib --locked` in this worktree.

| # | Before | After | Regression evidence | Commit |
|---|---|---|---|---|
| 1 | A valid uppercase or mixed-case BTIH URN was rejected. | URN prefix matching ignores case and preserves the original magnet URL. | `accepts_mixed_case_btih_urns` | `1a4e683` |
| 2 | A hybrid magnet could carry a malformed or conflicting v2 digest and still be accepted. | Every recognized v2 digest is validated and conflicts are rejected. | `validates_each_v2_identity_in_hybrid_magnets` | `1a4e683` |
| 3 | A signed HTTP download path with a `.TORRENT` extension was treated as a page or missed by hash extraction. | Recognize the direct file and hash regardless of extension casing. | `detects_uppercase_torrent_extensions_on_web_urls_only` | `1a4e683` |
| 4 | Hash inference from a URL admitted user-info forms rejected by the main reference parser. | Both paths reject credential-bearing URLs as torrent references. | `does_not_infer_hashes_from_password_bearing_urls` | `1a4e683` |
| 5 | A row rejected by strict filters could hide a later matching title for the same identity. | Deduplication only remembers releases actually returned. | `finds_the_later_filtered_release_and_replays_without_fetching` | `cb83861` |
| 6 | A paged search could show both a hash-named HTTP reference and a magnet for that hash. | Both representations use the same v1 identity when it can be extracted. | `page_identity_matches_web_and_magnet_for_the_same_infohash` | `cb83861` |
| 7 | Arabic-Indic and Persian digits were lost or rejected in technical claims and title comparisons. | Normalize both digit sets before extraction and token comparison. | `parses_arabic_and_persian_release_numbers` | `eb9b11c` |
| 8 | Other Unicode decimal scripts matched regexes but could panic during numeric conversion. | Unsupported digits no longer enter numeric conversion; other claims remain available. | `skips_unsupported_numeric_scripts_without_panicking` | `eb9b11c` |
| 9 | A filename extension could be reported as part of a release-group name. | Strip the recognized video extension while preserving dotted group names. | `file_extension_is_not_part_of_the_release_group` | `eb9b11c` |
| 10 | Words such as `Subwoofer` suppressed an adjacent audio language claim. | Only explicit subtitle tokens suppress an adjacent audio language claim. | `language_tags_skip_subtitle_labels` | `eb9b11c` |
