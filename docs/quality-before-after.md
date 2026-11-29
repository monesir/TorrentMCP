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
| 11 | Explicit episode zero was rejected or discarded. | Accept and extract episode zero, including season zero when supplied. | `episode_zero_is_a_valid_explicit_target_and_claim` | `7846ed6` |
| 12 | Compact episode ranges separated with an en dash were truncated. | Normalize common Unicode dashes before parsing ranges. | `reads_unicode_dash_in_compact_episode_ranges_and_roman_part_one` | `7846ed6` |
| 13 | Roman numeral I did not identify Part 1. | Interpret explicit Part I as part 1. | `reads_unicode_dash_in_compact_episode_ranges_and_roman_part_one` | `7846ed6` |
| 14 | Bracketed anime release groups were lost. | Read prefix groups such as [SubsPlease] and ignore technical tags. | `reads_prefix_anime_groups_without_promoting_technical_brackets` | `7846ed6` |
| 15 | Atmos speaker layouts lost the height channels. | Preserve the third component in 7.1.4 and 5.1.2. | `tracks_height_speakers_in_atmos_layouts` | `7846ed6` |
| 16 | UTF-32 subtitle files were mistaken for UTF-16 or rejected. | Decode UTF-32 with explicit BOM in either byte order and reject incomplete units. | `unicode_utf32_subtitles_are_decoded_in_both_byte_orders` | `f2e034d` |
| 17 | Fractional minutes and scientific notation were accepted as subtitle times. | Validate timestamp components and allow decimals only in seconds. | `cue_time_rejects_fractional_minutes_and_numeric_notation` | `f2e034d` |
| 18 | Shared Han characters alone could pass the Japanese script hint. | Expose the kana count and flag Han without kana separately. | `shared_han_characters_do_not_pass_japanese_script_hint_alone` | `f2e034d` |
| 19 | Sidecars with a script and region tag such as ara-Arab-SA were missed. | Recognize multi-part Arabic script and region labels. | `sidecars_recognize_arabic_script_and_region_tags` | `317cb1a` |
| 20 | Singular sign and song labels were not recognized as restricted. | Keep those sidecars as limited-only evidence. | `singular_sign_and_song_names_are_limited_sidecars` | `317cb1a` |
| 21 | Several forced Arabic sidecars could push the full Arabic subtitle past the inspection limit. | Prioritize a full Arabic sidecar before limited Arabic sidecars. | `full_arabic_sidecar_survives_the_limit_when_earlier_files_are_forced` | `317cb1a` |
| 22 | A missing canonical title discarded otherwise usable Kitsu entries. | Fall back to a provider title and retain the remaining aliases. | `kitsu_keeps_alternate_titles_when_canonical_is_missing` | `d5ff5fe` |
| 23 | Flexible date parsing could report noncanonical date strings as ISO dates. | Require YYYY-MM-DD shape and validate the calendar date. | `catalog_dates_are_iso_shaped_and_seasons_are_ordered` | `d5ff5fe` |
| 24 | TVmaze seasons remained in the arbitrary order received. | Sort by season number for stable navigation. | `catalog_dates_are_iso_shaped_and_seasons_are_ordered` | `d5ff5fe` |
| 25 | Leading-zero string IDs and numeric IDs could appear as separate TorBox transfers. | Normalize equivalent positive numeric IDs and reject out-of-range IDs. | `provider_ids_are_positive_and_canonical` | `d4ce7f4` |
| 26 | An uppercase magnet URI could pass account title redaction. | Suppress the URI regardless of case. | `omits_magnet_uris_in_account_title_fields_regardless_of_case` | `d4ce7f4` |
| 27 | An earlier waiting observation could hide a later ready transfer in the same scan. | Apply filters before marking a transfer returned. | `filtered_pagination_resumes_after_the_last_scanned_row_and_sends_only_get` | `d4ce7f4` |
