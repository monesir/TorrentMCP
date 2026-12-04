use super::{
    title::{TitlePrefixes, canonical_words, normalize_title},
    *,
};
use regex::Regex;
use std::sync::LazyLock;

pub(super) static YEAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:18[89][0-9]|19[0-9]{2}|20[0-9]{2}|2100)\b").unwrap());
static SEASON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:s|season[ ._-]*)([0-9]{1,3})(?:\b|e)").unwrap());
static ORDINAL_SEASON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b([0-9]{1,3})(?:st|nd|rd|th)[ ._-]+season\b(?:[ ._]*[-–][ ._]*([0-9]{1,4})(?:[ ._]*[-–][ ._]*([0-9]{1,4}))?(?:v[0-9]+)?\b)?",
    )
    .unwrap()
});
static SEASON_EPISODES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bs([0-9]{1,3})((?:e[0-9]{1,4})+(?:-e?[0-9]{1,4})?)\b").unwrap());
static EPISODE_NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)e([0-9]{1,4})").unwrap());
static EPISODES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:episodes?|ep|e)[ ._-]*([0-9]{1,4})(?:\s*[-–]\s*(?:ep|e)?([0-9]{1,4}))?\b")
        .unwrap()
});
static X_EPISODES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b([0-9]{1,2})x([0-9]{2})(?:-([0-9]{2}))?\b").unwrap());
static PART: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:part|pt)[ ._-]*([0-9]{1,2}|iii|ii|iv|vi|vii|viii|ix|x|v|i)\b").unwrap()
});
static RESOLUTION: LazyLock<Regex> = LazyLock::new(|| {
    // Russian trackers often type the suffix in Cyrillic: "1080р" (U+0440), "4К".
    Regex::new(r"(?i)\b(?:(480|576|720|1080|1440|2160|4320)[piрі]|([48][kк]))\b").unwrap()
});
static CODEC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:x264|h[ ._-]?264|avc|x265|h[ ._-]?265|hevc|av1|vp9|mpeg[ ._-]?2|xvid)\b")
        .unwrap()
});
static AUDIO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(\p{L}+)[ ._-]+(?:audio|dub|dubbed|dublado)\b").unwrap());
static SUBTITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(\p{L}+?)[ ._-]*(?:sub|subs|subtitles|subbed)\b").unwrap());
static COMPLETE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:complete|full[ ._-]+season|integrale|completa)\b").unwrap()
});
// S01-S05, S01-05
static SEASON_SPAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bs([0-9]{1,2})[ ._]*-[ ._]*s?([0-9]{1,2})\b").unwrap());
// Season 1-5, Seasons 1 to 5
static SEASON_RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bseasons?[ ._-]*([0-9]{1,2})[ ._]*(?:-|–|to|thru|through)[ ._]*([0-9]{1,2})\b")
        .unwrap()
});
// Season 1, 2, 3 / Seasons 1 & 2
static SEASON_LIST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bseasons?[ ._-]*([0-9]{1,2}(?:[ ._]*(?:,|&|and|\+)[ ._]*[0-9]{1,2})+)\b").unwrap()
});
static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9]+").unwrap());

fn part_number(token: &str) -> Option<u16> {
    token
        .parse()
        .ok()
        .or_else(|| match token.to_ascii_lowercase().as_str() {
            "i" => Some(1),
            "ii" => Some(2),
            "iii" => Some(3),
            "iv" => Some(4),
            "v" => Some(5),
            "vi" => Some(6),
            "vii" => Some(7),
            "viii" => Some(8),
            "ix" => Some(9),
            "x" => Some(10),
            _ => None,
        })
        .filter(|number| (1..=99).contains(number))
}

fn subtitle_language(token: &str) -> Option<&'static str> {
    // "ESub" is the usual tag for English subtitles.
    if token.eq_ignore_ascii_case("e") {
        return Some("en");
    }
    super::quality::language_code(token)
}

pub fn analyze_release(result: &SearchResult, request: &AnalysisRequest) -> ReleaseAnalysis {
    extract_release(result, Some(&TitlePrefixes::new(&request.target))).0
}

/// Audio claims in a filename are hints, separate from the inspected stream tags.
pub(crate) fn inspection_name_claims(
    name: &str,
) -> (QualitySignals, Vec<&'static str>, Vec<&'static str>) {
    let name = normalize_title(name, "filename").normalized;
    let mut quality = QualitySignals::default();
    let technical_suffix = RESOLUTION.find(&name).map(|part| &name[part.start()..]);
    super::quality::scan(technical_suffix.unwrap_or(&name), &name, &mut quality);
    let audio = AUDIO
        .captures_iter(&name)
        .filter_map(|label| super::quality::language_code(&label[1]))
        .chain(
            technical_suffix
                .into_iter()
                .flat_map(super::quality::audio_language_tags)
                .map(|(language, _)| language),
        )
        .collect();
    let subtitles = SUBTITLE.captures_iter(&name)
        .filter_map(|label| subtitle_language(&label[1]))
        .collect();
    (quality, audio, subtitles)
}

pub(super) fn extract_release(
    result: &SearchResult,
    target: Option<&TitlePrefixes>,
) -> (ReleaseAnalysis, usize) {
    let mut analysis = ReleaseAnalysis::default();
    let mut matched_titles = 0;
    let titles: Vec<_> = if result.observations.is_empty() {
        vec![("unattributed", result.title.as_str())]
    } else {
        result
            .observations
            .iter()
            .map(|origin| {
                (
                    origin.source_id.as_str(),
                    origin.raw_title.as_deref().unwrap_or(&origin.title),
                )
            })
            .collect()
    };
    for (title_index, (source_id, raw)) in titles.into_iter().enumerate() {
        let title = normalize_title(raw, source_id);
        let end = target.and_then(|target| target.end(&title.normalized));
        matched_titles += usize::from(end.is_some());
        // A numeric series title (e.g. 1923) must not become its release year.
        let metadata = &title.normalized[end.unwrap_or(0)..];
        let evidence = |token: &str, rule: &str| ExtractionEvidence {
            source_id: source_id.into(),
            title_index,
            token: token.into(),
            rule: rule.into(),
        };
        for found in YEAR.find_iter(metadata) {
            analysis.year.push(
                found.as_str().parse().unwrap(),
                evidence(found.as_str(), "year_label"),
                false,
            );
        }
        let ordinal_seasons = ORDINAL_SEASON.captures_iter(metadata).collect::<Vec<_>>();
        let inside_ordinal_season = |start: usize| {
            ordinal_seasons.iter().any(|ordinal| {
                let span = ordinal.get(0).unwrap();
                span.start() <= start && start < span.end()
            })
        };
        for found in &ordinal_seasons {
            analysis.season.push(
                found[1].parse().unwrap(),
                evidence(&found[0], "ordinal_season_label"),
                false,
            );
        }
        for found in SEASON.captures_iter(metadata) {
            // "2nd Season - 01" labels season 2, episode 1. Do not let
            // the conventional parser reinterpret its "Season - 01" as S01.
            let start = found.get(0).unwrap().start();
            if inside_ordinal_season(start) {
                continue;
            }
            if let Ok(value) = found[1].parse() {
                analysis
                    .season
                    .push(value, evidence(&found[0], "season_label"), false);
            }
        }
        // Multi-season packs name each season they contain.
        for (pattern, rule) in [
            (&*SEASON_SPAN, "season_span_label"),
            (&*SEASON_RANGE, "season_range_label"),
        ] {
            for found in pattern.captures_iter(metadata) {
                if inside_ordinal_season(found.get(0).unwrap().start()) {
                    continue;
                }
                let (Ok(first), Ok(last)) = (found[1].parse::<u16>(), found[2].parse::<u16>())
                else {
                    continue;
                };
                if first < last && last - first <= 50 {
                    for value in first..=last {
                        analysis
                            .season
                            .push(value, evidence(&found[0], rule), false);
                    }
                }
            }
        }
        for found in SEASON_LIST.captures_iter(metadata) {
            if inside_ordinal_season(found.get(0).unwrap().start()) {
                continue;
            }
            for number in NUMBER.find_iter(&found[1]) {
                if let Ok(value) = number.as_str().parse() {
                    analysis
                        .season
                        .push(value, evidence(&found[0], "season_list_label"), false);
                }
            }
        }
        let mut title_ranges = Vec::new();
        let mut range_evidence = Vec::new();
        let mut record_range = |start: &str, end: Option<&str>, token: &str, rule: &str| {
            let Ok(start) = start.parse::<u16>() else {
                analysis.issues.push("invalid_episode_range".into());
                return;
            };
            let end = end.map_or(Ok(start), str::parse::<u16>);
            let Ok(end) = end else {
                analysis.issues.push("invalid_episode_range".into());
                return;
            };
            if start > end || end > 9999 {
                analysis.issues.push("invalid_episode_range".into());
                return;
            }
            let range = EpisodeRange { start, end };
            if !title_ranges.contains(&range) {
                title_ranges.push(range);
            }
            range_evidence.push(evidence(token, rule));
        };
        for found in SEASON_EPISODES.captures_iter(metadata) {
            let (listed, range_end) = found[2]
                .split_once('-')
                .map_or((found[2].as_ref(), None), |(listed, end)| {
                    (listed, Some(end.trim_start_matches(['e', 'E'])))
                });
            let numbers: Vec<_> = EPISODE_NUMBER.captures_iter(listed).collect();
            for (index, number) in numbers.iter().enumerate() {
                record_range(
                    &number[1],
                    if index + 1 == numbers.len() {
                        range_end
                    } else {
                        None
                    },
                    &found[0],
                    "season_episode_label",
                );
            }
        }
        for found in EPISODES.captures_iter(metadata) {
            record_range(
                &found[1],
                found.get(2).map(|value| value.as_str()),
                &found[0],
                "episode_label",
            );
        }
        for found in &ordinal_seasons {
            if let Some(episode) = found.get(2) {
                record_range(
                    episode.as_str(),
                    found.get(3).map(|end| end.as_str()),
                    &found[0],
                    "ordinal_season_episode_label",
                );
            }
        }
        for found in X_EPISODES.captures_iter(metadata) {
            analysis.season.push(
                found[1].parse().unwrap(),
                evidence(&found[0], "season_x_episode_label"),
                false,
            );
            record_range(
                &found[2],
                found.get(3).map(|value| value.as_str()),
                &found[0],
                "season_x_episode_label",
            );
        }
        for found in PART.captures_iter(metadata) {
            if let Some(value) = part_number(&found[1]) {
                analysis
                    .part
                    .push(value, evidence(&found[0], "explicit_part_label"), false);
            }
        }
        if end.is_some()
            && let Some(token) = canonical_words(metadata).first()
            && let Some(value) = part_number(token)
        {
            analysis.part.push(
                value,
                evidence(token, "part_suffix_after_requested_title"),
                true,
            );
        }
        for found in RESOLUTION.captures_iter(metadata) {
            let height = found
                .get(1)
                .map(|value| value.as_str().parse().unwrap())
                .unwrap_or_else(|| {
                    if found[2].starts_with('4') {
                        2160
                    } else {
                        4320
                    }
                });
            analysis
                .resolution
                .push(height, evidence(&found[0], "resolution_label"), false);
        }
        for found in CODEC.find_iter(metadata) {
            let key = canonical_words(found.as_str()).join("");
            let value = match key.as_str() {
                "x264" | "h264" | "avc" => "h264",
                "x265" | "h265" | "hevc" => "hevc",
                "av1" => "av1",
                "mpeg2" => "mpeg2",
                _ => "xvid",
            };
            analysis.video_codec.push(
                value.into(),
                evidence(found.as_str(), "video_codec_label"),
                false,
            );
        }
        for found in AUDIO.captures_iter(metadata) {
            if let Some(code) = super::quality::language_code(&found[1]) {
                analysis.audio_language.push(
                    code.into(),
                    evidence(&found[0], "explicit_audio_language_label"),
                    false,
                );
            }
        }
        for (code, token) in super::quality::audio_language_tags(metadata) {
            analysis
                .audio_language
                .push(code.into(), evidence(&token, "audio_language_tag"), true);
        }
        for found in SUBTITLE.captures_iter(metadata) {
            if let Some(code) = subtitle_language(&found[1]) {
                analysis.subtitle_language.push(
                    code.into(),
                    evidence(&found[0], "explicit_subtitle_language_label"),
                    false,
                );
            }
        }
        for (value, token) in super::quality::source_formats(metadata) {
            analysis.source_format.push(
                value.into(),
                evidence(&token, "source_format_label"),
                false,
            );
        }
        for (value, token) in super::quality::release_sources(metadata) {
            analysis.release_source.push(
                value.into(),
                evidence(&token, "release_source_label"),
                false,
            );
        }
        super::quality::scan(metadata, &title.normalized, &mut analysis.quality);
        if !title_ranges.is_empty() {
            title_ranges.sort_by_key(|range| (range.start, range.end));
            let mut merged: Vec<EpisodeRange> = Vec::new();
            for range in title_ranges {
                if let Some(previous) = merged.last_mut()
                    && range.start <= previous.end.saturating_add(1)
                {
                    previous.end = previous.end.max(range.end);
                } else {
                    merged.push(range);
                }
            }
            let title_ranges = merged;
            for found in range_evidence {
                analysis.episodes.push(title_ranges.clone(), found, false);
            }
            let coverage =
                if title_ranges.len() == 1 && title_ranges[0].start == title_ranges[0].end {
                    CoverageKind::SingleEpisode
                } else {
                    CoverageKind::EpisodeBatch
                };
            analysis.coverage.push(
                coverage,
                evidence(metadata, "coverage_from_episode_labels"),
                true,
            );
        } else if let Some(token) = (analysis
            .season
            .claims
            .iter()
            .filter(|claim| {
                claim
                    .evidence
                    .iter()
                    .any(|found| found.title_index == title_index)
            })
            .count()
            > 1)
        .then(|| SEASON.find(metadata).map_or("", |found| found.as_str()))
        {
            analysis.coverage.push(
                CoverageKind::MultiSeasonPack,
                evidence(token, "several_seasons_in_one_title"),
                true,
            );
        } else if let Some(found) = COMPLETE.find(metadata) {
            analysis.coverage.push(
                CoverageKind::CompleteClaim,
                evidence(found.as_str(), "complete_is_only_a_title_claim"),
                false,
            );
        } else if let Some(found) = SEASON
            .find(metadata)
            .or_else(|| ORDINAL_SEASON.find(metadata))
        {
            analysis.coverage.push(
                CoverageKind::SeasonPack,
                evidence(found.as_str(), "season_without_episode_label"),
                true,
            );
        }
        analysis.titles.push(title);
    }
    analysis.issues.sort();
    analysis.issues.dedup();
    (analysis, matched_titles)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract(title: &str) -> ReleaseAnalysis {
        extract_release(&SearchResult {
            title: title.into(),
            reference: crate::TorrentReference::Magnet {
                uri: format!("magnet:?xt=urn:btih:{}", "a".repeat(40)),
                info_hash_v1: Some("a".repeat(40)),
            },
            observations: vec![],
        }, None).0
    }

    #[test]
    fn parses_arabic_and_persian_release_numbers() {
        let result = extract("Work ۲۰۲۴ S٠٢E۰۵ 1080p");
        assert_eq!(result.year.claims.iter().map(|claim| claim.value).collect::<Vec<_>>(), [2024]);
        assert_eq!(result.season.claims.iter().map(|claim| claim.value).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn skips_unsupported_numeric_scripts_without_panicking() {
        let result = extract("Work 20२३ २nd Season ३x०२ 2160p");
        assert!(result.year.claims.is_empty());
        assert!(result.season.claims.is_empty());
        assert_eq!(result.resolution.claims.iter().map(|claim| claim.value).collect::<Vec<_>>(), [2160]);
    }

    #[test]
    fn episode_zero_is_a_valid_explicit_target_and_claim() {
        let request: AnalysisRequest = serde_json::from_value(serde_json::json!({
            "target":{"title":"Work","season":2,"episodes":{"start":0,"end":0}}
        })).unwrap();
        request.validate().unwrap();
        let result = extract("Work S02E00 1080p");
        assert_eq!(result.episodes.claims[0].value, vec![EpisodeRange { start:0, end:0 }]);
    }

    #[test]
    fn reads_unicode_dash_in_compact_episode_ranges_and_roman_part_one() {
        let result = extract("Work Part I S02E01–E03 1080p");
        assert_eq!(result.part.claims[0].value, 1);
        assert!(result.episodes.claims[0].value.contains(&EpisodeRange { start:1, end:3 }));
    }
}
