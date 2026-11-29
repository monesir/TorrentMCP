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
| 28 | Torrent catalogs dropped episode zero even when the path explicitly identified it. | Include episode zero in file-based coverage. | `recognizes_special_zero_in_torrent_paths` | `4aed26a` |
| 29 | Compact file ranges lost the last episode when a dash was followed directly by a number. | Parse explicit ranges in both S/E and NxEE naming. | `recognizes_explicit_ranges_in_both_numbering_styles` | `4aed26a` |
| 30 | Windows-style file paths could take the episode number from a directory name. | Use only the file's basename to extract the episode. | `only_the_filename_supplies_an_episode_label_on_windows_paths` | `4aed26a` |
| 31 | An unseasoned episode could fill a gap in the wrong season of a mixed pack. | Leave the gap unverified when another explicit season is present. | `unseasoned_episode_does_not_fill_a_gap_when_other_seasons_are_present` | `4aed26a` |
| 32 | Pack comparison missed audio-channel and subtitle-codec variation. | Report these differences from probed streams. | `signatures_distinguish_channel_counts_and_subtitle_codecs` | `4aed26a` |
| 33 | Oversized trailers and creditless openings could displace real episodes in automatic samples. | Exclude explicitly labeled extras before the size heuristic. | `sampling_picks_a_typical_video_or_spreads_over_episodes_skipping_extras` | `4aed26a` |
| 34 | Requesting zero programmatic samples still selected a file. | Return an empty sample list for zero. | `sampling_picks_a_typical_video_or_spreads_over_episodes_skipping_extras` | `4aed26a` |
| 35 | Inspection skipped channel mismatch warnings when a filename claimed height speakers. | Compare the full claimed channel total against inspected audio. | `maps_height_speaker_layouts_to_channel_totals` | `9c42ada` |
| 36 | Fractional byte thresholds were rounded down before applying the comparison operator. | Map each exact threshold to the correct feasible integer boundary. | `compares_integer_sizes_against_exact_fractional_bounds` | `d594264` |
| 37 | Long Unicode download names could lose their media extension or exceed the intended UTF-16 length. | Preserve the extension while fitting the name in 180 UTF-16 units. | `truncates_utf16_names_without_losing_the_media_extension` | `7aacdcb` |
| 38 | Some Windows device names and control characters survived the download filename sanitizer. | Neutralize the additional device forms and replace all controls. | `avoids_extended_windows_device_names_and_control_characters` | `7aacdcb` |
| 39 | A CR-only subtitle file yielded no reliable cues. | Parse classic carriage-return line endings while preserving the source bytes. | `reads_old_mac_lines_and_counts_duplicates_without_merging_overlap` | `e33b3f3` |
| 40 | Exact duplicate cues appeared only as generic overlap. | Count duplicates separately for review. | `reads_old_mac_lines_and_counts_duplicates_without_merging_overlap` | `e33b3f3` |
| 41 | Timing diagnostics did not report the longest interior interval without a cue. | Report the longest gap after merging overlapping timing spans. | `reads_old_mac_lines_and_counts_duplicates_without_merging_overlap` | `e33b3f3` |
| 42 | SRT dialogue containing a clock and an arrow could be mistaken for a cue header. | Require both sides to look like timestamps unless a cue number explicitly marks the header. | `srt_dialogue_can_contain_a_clock_and_an_arrow` | `e33b3f3` |
| 43 | A bare name like mp4 could be reported as a playable media file. | Require a real filename extension. | `requires_filename_extension_and_recognizes_additional_media_types` | `fd9ddeb` |
| 44 | Common media forms including MTS, M4B, Opus and SUP were treated as miscellaneous files. | Classify the additional formats and accept previously saved miscellaneous rows for these extensions. | `requires_filename_extension_and_recognizes_additional_media_types` | `fd9ddeb` |
| 45 | Reattaching a refreshed subtitle consumed another entry and retained stale duplicate evidence. | Replace the matching role/path evidence in the new revision. | `reattaching_a_subtitle_refreshes_its_evidence_and_rearchiving_keeps_revision` | `ce57f56` |
| 46 | Archiving an already archived request advanced its revision. | Keep the existing revision after checking the caller's expected revision. | `reattaching_a_subtitle_refreshes_its_evidence_and_rearchiving_keeps_revision` | `ce57f56` |
| 47 | One corrupt request record prevented listing all healthy requests. | Return healthy records and report how many unreadable records were encountered. | `corrupt_latest_is_not_silently_replaced_and_paths_are_bounded` | `ce57f56` |
| 48 | Provider selection excluded audio—even an explicitly named track—and several supported video formats. | Reuse media classification, allow exact audio choices and retain automatic video preference in mixed packs. | `provider_download_accepts_audio_and_extended_video_formats` | `e045024` |
| 49 | A provider manifest with Windows separators could put the directory name in the output filename. | Use the basename in either separator style and reject empty names. | `provider_download_uses_only_the_basename_on_windows_style_manifests` | `e045024` |
| 50 | Slash variants of the same provider path could select the same file twice. | Reject duplicate normalized selections. | `provider_file_selection_rejects_duplicate_path_spelling` | `e045024` |

## Verification

- Baseline at `007ed0f`: `cargo test --lib --locked -q` reported 191 passed and 2 ignored.
- Quality branch: `cargo test --lib --test release_analysis --test torrent_workflow --locked -q` passed 228 library tests and 26 release-analysis tests. Two library tests were ignored.
- Final torrent-workflow rerun: 11 passed, including `catalog_reader_accepts_older_classification_for_newly_recognized_media` in `94ff7bc`.
- MCP transport and contract suite: `cargo test --test mcp --locked -q` reported 8 passed.
- Checks use deterministic fixtures and local provider mocks. Production installations and provider accounts were left untouched.
