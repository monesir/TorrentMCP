//! Read-only subtitle suitability evidence, separate from synchronization.
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::OnceLock,
};
use tokio_util::sync::CancellationToken;

const MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_CUES: usize = 100_000;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    subtitle_path: PathBuf,
    #[serde(default)]
    media_duration_seconds: Option<f64>,
    #[serde(default)]
    expected_language: Option<String>,
    #[serde(default = "default_reading_speed")]
    max_characters_per_second: f64,
}
fn default_reading_speed() -> f64 {
    25.0
}
pub(crate) struct Cue {
    pub(crate) start: f64,
    pub(crate) end: f64,
    pub(crate) text: String,
    pub(crate) style: String,
}

pub(crate) struct SubtitleDocument {
    pub(crate) cues: Vec<Cue>,
    pub(crate) invalid: usize,
    pub(crate) sha256: String,
    bytes: usize,
    format: String,
    encoding: &'static str,
}

pub(crate) async fn call(args: Value, cancel: CancellationToken) -> Value {
    match tokio::task::spawn_blocking(move || inspect(args, &cancel)).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => crate::progressive_search::failure(e),
        Err(_) => crate::progressive_search::failure("Subtitle diagnostic worker failed"),
    }
}
fn inspect(args: Value, cancel: &CancellationToken) -> Result<Value, String> {
    let request: Request = serde_json::from_value(args).map_err(|e| e.to_string())?;
    let path = &request.subtitle_path;
    if request
        .media_duration_seconds
        .is_some_and(|n| !n.is_finite() || n <= 0.0 || n > 86400.0)
    {
        return Err("media_duration_seconds must be finite and within 0..86400".into());
    }
    if !request.max_characters_per_second.is_finite()
        || !(1.0..=100.0).contains(&request.max_characters_per_second)
    {
        return Err("max_characters_per_second must be 1..100".into());
    }
    if request
        .expected_language
        .as_ref()
        .is_some_and(|s| !["ar", "en", "ja"].contains(&s.as_str()))
    {
        return Err("Script hints support expected_language ar/en/ja only; these are not language verification".into());
    }
    if cancel.is_cancelled() {
        return Err("Subtitle diagnostics cancelled".into());
    }
    let SubtitleDocument {
        mut cues,
        invalid,
        sha256,
        bytes,
        format,
        encoding,
    } = read_subtitle(path)?;
    if cancel.is_cancelled() {
        return Err("Subtitle diagnostics cancelled".into());
    }
    let out_of_order = cues
        .windows(2)
        .filter(|pair| pair[1].start < pair[0].start)
        .count();
    let mut empty = 0;
    let mut fast = 0;
    let mut arabic = 0;
    let mut latin = 0;
    let mut japanese = 0;
    let mut kana = 0;
    let mut signs_style = 0;
    let mut mojibake = 0;
    let mut replacement = 0;
    for cue in &cues {
        let visible = visible_text(&cue.text);
        let characters = visible.chars().filter(|c| !c.is_whitespace() && !c.is_control() && !matches!(*c,'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')).count();
        if characters == 0 {
            empty += 1;
        }
        if characters as f64 / (cue.end - cue.start) > request.max_characters_per_second {
            fast += 1;
        }
        arabic += visible.chars().filter(|c| is_arabic_script(*c)).count();
        latin += visible.chars().filter(char::is_ascii_alphabetic).count();
        japanese += visible
            .chars()
            .filter(|c| matches!(*c,'\u{3040}'..='\u{30ff}'|'\u{4e00}'..='\u{9fff}'))
            .count();
        kana += visible.chars().filter(|c| matches!(*c, '\u{3041}'..='\u{3096}' | '\u{30a1}'..='\u{30fa}' | '\u{ff66}'..='\u{ff9d}')).count();
        replacement += visible.matches('\u{fffd}').count();
        // A hint used by the existing encoding-repair workflow, never an automatic rewrite.
        mojibake += ["Ø§", "Ù„", "Ø©", "Ã©", "â€"]
            .iter()
            .map(|pattern| visible.matches(pattern).count())
            .sum::<usize>();
        if cue.style.split(|c: char| !c.is_alphanumeric()).any(|s| {
            ["sign", "signs", "song", "songs", "op", "ed", "karaoke"]
                .iter()
                .any(|name| s.eq_ignore_ascii_case(name))
        }) {
            signs_style += 1;
        }
    }
    cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    let first = cues.first().map(|c| c.start);
    let last = cues.iter().map(|c| c.end).max_by(f64::total_cmp);
    let mut overlap = 0;
    let mut duplicate = 0;
    let mut longest_internal_gap: Option<f64> = None;
    let mut exact_cues = std::collections::HashSet::new();
    let mut active = 0.0;
    let mut union_end = 0.0;
    for cue in &cues {
        if !exact_cues.insert((cue.start.to_bits(), cue.end.to_bits(), &cue.style, &cue.text)) {
            duplicate += 1;
        }
        if union_end > 0.0 && cue.start > union_end {
            let gap = cue.start - union_end;
            longest_internal_gap = Some(longest_internal_gap.map_or(gap, |old| old.max(gap)));
        }
        if cue.start < union_end {
            overlap += 1;
        }
        active += (cue.end - cue.start.max(union_end)).max(0.0);
        union_end = union_end.max(cue.end);
    }
    let mut issues: Vec<&str> = Vec::new();
    if cues.is_empty() {
        issues.push("no_valid_cues");
    }
    if invalid > 0 {
        issues.push("invalid_cues");
    }
    if out_of_order > 0 {
        issues.push("out_of_order");
    }
    if overlap > 0 {
        issues.push("overlap_requires_context");
    }
    if duplicate > 0 {
        issues.push("exact_duplicate_cues");
    }
    if empty > 0 {
        issues.push("empty_text_cues");
    }
    if fast > 0 {
        issues.push("high_estimated_reading_speed");
    }
    if replacement > 0 || mojibake >= 3 {
        issues.push("possible_encoding_damage");
    }
    if !cues.is_empty() && signs_style * 5 >= cues.len() * 4 {
        issues.push("mostly_signs_or_song_styles_hint");
    }
    if let Some(duration) = request.media_duration_seconds {
        if last.is_some_and(|end| end > duration + 2.0) {
            issues.push("cues_beyond_supplied_duration");
        }
        if last.is_some_and(|end| end < duration * 0.75) {
            issues.push("ends_early_against_supplied_duration");
        }
        if first.is_some_and(|start| start > duration * 0.25) {
            issues.push("starts_late_against_supplied_duration");
        }
    }
    let expected_count = match request.expected_language.as_deref() {
        Some("ar") => Some(arabic),
        Some("en") => Some(latin),
        Some("ja") => Some(japanese),
        _ => None,
    };
    if expected_count == Some(0) {
        issues.push("expected_script_not_observed");
    } else if request.expected_language.as_deref() == Some("ja") && kana == 0 {
        issues.push("shared_cjk_script_without_kana");
    }
    Ok(
        json!({"schema_version":1,"state":"completed","subtitle_path":path,"sha256":sha256,"bytes":bytes,"format":format,"encoding":encoding,
        "assessment":if issues.is_empty(){"no_structural_issues_detected"}else{"needs_review"},"issues":issues,
        "cues":{"valid":cues.len(),"invalid":invalid,"out_of_order":out_of_order,"overlapping":overlap,"exact_duplicates":duplicate,"empty_text":empty,"high_estimated_reading_speed":fast,"signs_or_song_style_hints":signs_style},
        "timing":{"first_seconds":first,"last_seconds":last,"active_seconds":active,"longest_internal_gap_seconds":longest_internal_gap,"supplied_media_duration_seconds":request.media_duration_seconds,"duration_source":request.media_duration_seconds.map(|_|"caller_unverified"),"active_fraction":request.media_duration_seconds.map(|d|active/d),"last_cue_fraction":request.media_duration_seconds.and_then(|d|last.map(|end|end/d))},
        "text_hints":{"arabic_characters":arabic,"ascii_letters":latin,"cjk_characters":japanese,"kana_characters":kana,"replacement_characters":replacement,"mojibake_patterns":mojibake,"expected_language":request.expected_language,"max_characters_per_second":request.max_characters_per_second},
        "synchronization_verified":false,"language_verified":false,"translation_quality_verified":false,"completeness_verified":false,"file_modified":false,
        "limitations":["Structural and script hints only; no dialogue, semantic translation or synchronization check.","Overlap is common in styled anime subtitles. Signs/song styles and early end can be intentional; the agent reviews them.","A whole-work timing span or active-time ratio does not prove complete dialogue coverage. Reading speed is an approximate visible-character metric."]}),
    )
}

pub(crate) fn read_subtitle(path: &Path) -> Result<SubtitleDocument, String> {
    let path_text = path.to_string_lossy();
    // Windows recognizes both slash styles in UNC paths.
    let has_network_prefix = path_text
        .as_bytes()
        .get(..2)
        .is_some_and(|prefix| prefix.iter().all(|&byte| matches!(byte, b'/' | b'\\')));
    if !path.is_absolute() || path_text.contains("://") || has_network_prefix {
        return Err("Choose an absolute local subtitle path; no network reads".into());
    }
    if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Err("Not a regular subtitle file".into());
    }
    let file = File::open(path).map_err(|_| "Subtitle unreadable")?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("Subtitle exceeds 8 MiB limit".into());
    }
    let (text, encoding) = decode(&bytes)?;
    let text = if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text
    };
    let extension = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let (cues, invalid) = match extension.as_str() {
        "ass" | "ssa" => parse_ass(&text)?,
        "srt" => parse_srt(&text)?,
        "vtt" => parse_vtt(&text)?,
        _ => return Err("Unsupported subtitle format; use SRT, VTT, ASS or SSA".into()),
    };
    Ok(SubtitleDocument {
        cues,
        invalid,
        sha256: format!("{:x}", Sha256::digest(&bytes)),
        bytes: bytes.len(),
        format: extension,
        encoding,
    })
}

fn decode(bytes: &[u8]) -> Result<(String, &'static str), String> {
    if bytes.starts_with(&[0xff, 0xfe, 0, 0]) || bytes.starts_with(&[0, 0, 0xfe, 0xff]) {
        let little_endian = bytes[0] == 0xff;
        let mut units = bytes[4..].chunks_exact(4);
        if !units.remainder().is_empty() {
            return Err("Incomplete UTF-32 code unit".into());
        }
        let text = units.try_fold(String::new(), |mut text, unit| {
            let unit: [u8; 4] = unit.try_into().expect("chunks of four bytes");
            let scalar = if little_endian { u32::from_le_bytes(unit) } else { u32::from_be_bytes(unit) };
            text.push(char::from_u32(scalar).filter(|c| *c != '\0').ok_or("Invalid UTF-32 subtitle text")?);
            Ok::<String, &str>(text)
        })?;
        return Ok((text, if little_endian { "utf-32le" } else { "utf-32be" }));
    }
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        let (decoder, name) = if bytes[0] == 0xff {
            (encoding_rs::UTF_16LE, "utf-16le")
        } else {
            (encoding_rs::UTF_16BE, "utf-16be")
        };
        let (text, errors) = decoder.decode_without_bom_handling(&bytes[2..]);
        if errors {
            return Err("Invalid UTF-16; encoding was not guessed or repaired".into());
        }
        Ok((text.into_owned(), name))
    } else {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| "Invalid UTF-8; legacy encoding requires explicit diagnosis/repair")?;
        Ok((
            text.trim_start_matches('\u{feff}').into(),
            if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
                "utf-8-bom"
            } else {
                "utf-8"
            },
        ))
    }
}
fn time(value: &str) -> Option<f64> {
    let value = value.trim().replace(',', ".");
    let fields: Vec<_> = value.split(':').collect();
    if !(2..=3).contains(&fields.len()) {
        return None;
    }
    let mut total = 0.0;
    for (i, field) in fields.iter().enumerate() {
        let integral = field.bytes().all(|b| b.is_ascii_digit());
        let decimal_seconds = i + 1 == fields.len()
            && field.split_once('.').is_some_and(|(a, b)| {
                !a.is_empty() && !b.is_empty() && a.bytes().chain(b.bytes()).all(|b| b.is_ascii_digit())
            });
        if !integral && !decimal_seconds {
            return None;
        }
        let number: f64 = field.parse().ok()?;
        if !number.is_finite() || number < 0.0 || (i > 0 && number >= 60.0) {
            return None;
        }
        total = total * 60.0 + number;
    }
    Some(total)
}
fn push(
    cues: &mut Vec<Cue>,
    invalid: &mut usize,
    start: Option<f64>,
    end: Option<f64>,
    text: String,
    style: String,
) -> Result<(), String> {
    if cues.len() + *invalid >= MAX_CUES {
        return Err("Subtitle exceeds 100000-cue limit".into());
    }
    match (start, end) {
        (Some(start), Some(end)) if end > start && end <= 86400.0 => cues.push(Cue {
            start,
            end,
            text,
            style,
        }),
        _ => *invalid += 1,
    }
    Ok(())
}
fn timing_fields(line: &str) -> Option<(&str, &str)> {
    let (start, end) = line.split_once("-->")?;
    Some((start.trim(), end.split_whitespace().next().unwrap_or("")))
}

fn parse_srt(text: &str) -> Result<(Vec<Cue>, usize), String> {
    let lines: Vec<_> = text.lines().collect();
    let mut headers = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let Some((start, end)) = timing_fields(line) else {
            continue;
        };
        let numbered = index > 0
            && cue_number(lines[index - 1])
            && (index == 1 || lines[index - 2].trim().is_empty());
        // An arrow in dialogue is not a timestamp line.
        let timestamp_shape = |value: &str| {
            value.contains(':') && value.as_bytes().first().is_some_and(u8::is_ascii_digit)
                && value.bytes().all(|b| b.is_ascii_digit() || b":,.".contains(&b))
        };
        if numbered || timestamp_shape(start) && timestamp_shape(end) {
            headers.push((index, usize::from(numbered), start, end));
        }
        if headers.len() > MAX_CUES {
            return Err("Subtitle exceeds 100000-cue limit".into());
        }
    }
    let mut cues = Vec::new();
    let mut invalid = 0;
    for (i, &(index, _, start, end)) in headers.iter().enumerate() {
        let until = headers
            .get(i + 1)
            .map_or(lines.len(), |&(next, number, _, _)| next - number);
        let body = lines[index + 1..until].join("\n");
        push(
            &mut cues,
            &mut invalid,
            time(start),
            time(end),
            body.trim_end().into(),
            String::new(),
        )?;
    }
    Ok((cues, invalid))
}

fn cue_number(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit())
}

fn parse_vtt(text: &str) -> Result<(Vec<Cue>, usize), String> {
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return Err("Missing WEBVTT header".into());
    };
    if header != "WEBVTT" && !header.starts_with("WEBVTT ") && !header.starts_with("WEBVTT\t") {
        return Err("Missing WEBVTT header".into());
    }
    // Header metadata belongs before the first blank line.
    let mut lines = lines.skip_while(|line| !line.trim().is_empty()).peekable();
    let mut cues = Vec::new();
    let mut invalid = 0;
    while let Some(first) = lines.next() {
        let first = first.trim();
        if first.is_empty() {
            continue;
        }
        let mut block = vec![first];
        while lines.peek().is_some_and(|line| !line.trim().is_empty()) {
            block.push(lines.next().unwrap());
        }
        if first == "NOTE"
            || first.starts_with("NOTE ")
            || first.starts_with("NOTE\t")
            || matches!(first, "STYLE" | "REGION")
        {
            continue;
        }
        let timing_index = usize::from(!first.contains("-->"));
        let timings = block.get(timing_index).and_then(|line| timing_fields(line));
        if let Some((start, end)) = timings {
            push(
                &mut cues,
                &mut invalid,
                time(start),
                time(end),
                block[timing_index + 1..].join("\n"),
                String::new(),
            )?;
        } else {
            push(
                &mut cues,
                &mut invalid,
                None,
                None,
                String::new(),
                String::new(),
            )?;
        }
    }
    Ok((cues, invalid))
}
fn parse_ass(text: &str) -> Result<(Vec<Cue>, usize), String> {
    let mut fields: Option<Vec<String>> = None;
    let mut cues = Vec::new();
    let mut invalid = 0;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            fields = if line.eq_ignore_ascii_case("[events]") {
                Some(vec![])
            } else {
                None
            };
            continue;
        }
        let Some((kind, value)) = line.split_once(':') else {
            continue;
        };
        let Some(format) = fields.as_mut() else {
            continue;
        };
        if kind.eq_ignore_ascii_case("format") {
            *format = value
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .collect();
            continue;
        }
        if !kind.eq_ignore_ascii_case("dialogue") {
            continue;
        }
        let text_position = format.iter().position(|s| s == "text");
        let values = text_position.and_then(|position| ass_values(value, format.len(), position));
        let field = |name: &str| {
            format
                .iter()
                .position(|s| s == name)
                .and_then(|i| values.as_ref().and_then(|v| v.get(i).copied()))
        };
        push(
            &mut cues,
            &mut invalid,
            field("start").and_then(time),
            field("end").and_then(time),
            field("text").unwrap_or("").into(),
            field("style").unwrap_or("").trim().into(),
        )?;
    }
    Ok((cues, invalid))
}
fn ass_values(value: &str, count: usize, text_position: usize) -> Option<Vec<&str>> {
    let mut values = Vec::new();
    let mut rest = value;
    for _ in 0..text_position {
        let (head, tail) = rest.split_once(',')?;
        values.push(head);
        rest = tail;
    }
    let mut right = Vec::new();
    for _ in text_position + 1..count {
        let (head, tail) = rest.rsplit_once(',')?;
        right.push(tail);
        rest = head;
    }
    values.push(rest);
    values.extend(right.into_iter().rev());
    Some(values)
}
pub(crate) fn is_arabic_script(c: char) -> bool {
    matches!(c, '\u{0620}'..='\u{063f}' | '\u{0641}'..='\u{064a}' | '\u{066e}'..='\u{06d3}' |
                '\u{fb50}'..='\u{fdff}' | '\u{fe70}'..='\u{fefc}')
}

pub(crate) fn visible_text(text: &str) -> String {
    static TAGS: OnceLock<regex::Regex> = OnceLock::new();
    let tags = TAGS.get_or_init(|| regex::Regex::new(r"\{[^}]*\}|<[^>]*>").unwrap());
    html_escape::decode_html_entities(
        &tags
            .replace_all(text, "")
            .replace("\\N", " ")
            .replace("\\n", " ")
            .replace("\\h", " "),
    )
    .into_owned()
}
pub(crate) fn schema() -> Value {
    json!({"type":"object","properties":{"subtitle_path":{"type":"string"},"media_duration_seconds":{"type":"number","exclusiveMinimum":0,"maximum":86400,"description":"Optional caller-supplied duration of the selected file. Early/late span is a hint, not proof of completeness."},"expected_language":{"type":"string","enum":["ar","en","ja"],"description":"Expected script hint only; never verified language or translation quality."},"max_characters_per_second":{"type":"number","minimum":1,"maximum":100,"default":25}},"required":["subtitle_path"],"additionalProperties":false})
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_old_mac_lines_and_counts_duplicates_without_merging_overlap() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("classic.srt");
        let contents = "1\r00:00:01,000 --> 00:00:02,000\rA\r\r2\r00:00:01,000 --> 00:00:02,000\rA\r\r3\r00:00:05,000 --> 00:00:06,000\rB";
        std::fs::write(&path, contents).unwrap();
        let report = super::inspect(serde_json::json!({"subtitle_path":path}),
                                    &tokio_util::sync::CancellationToken::new()).unwrap();
        assert_eq!(report["cues"]["valid"], 3);
        assert_eq!(report["cues"]["exact_duplicates"], 1);
        assert_eq!(report["timing"]["longest_internal_gap_seconds"], 3.0);
        assert_eq!(std::fs::read_to_string(path).unwrap(), contents);
    }

    #[test]
    fn srt_dialogue_can_contain_a_clock_and_an_arrow() {
        let (cues, invalid) = super::parse_srt("1\n00:00:01,000 --> 00:00:06,000\n7:00 meeting --> Room B").unwrap();
        assert_eq!(cues[0].text, "7:00 meeting --> Room B");
        assert_eq!(invalid, 0);
    }
    #[test]
    fn unicode_utf32_subtitles_are_decoded_in_both_byte_orders() {
        let text = "1\n00:00:01,000 --> 00:00:02,000\nمرحبا 🎬";
        for (bom, little_endian, expected) in [
            ([0xff, 0xfe, 0, 0], true, "utf-32le"),
            ([0, 0, 0xfe, 0xff], false, "utf-32be"),
        ] {
            let mut bytes = bom.to_vec();
            for c in text.chars() {
                let n = c as u32;
                bytes.extend(if little_endian { n.to_le_bytes() } else { n.to_be_bytes() });
            }
            let (decoded, encoding) = super::decode(&bytes).unwrap();
            assert_eq!(decoded, text);
            assert_eq!(encoding, expected);
            bytes.push(0);
            assert!(super::decode(&bytes).is_err());
        }
    }

    #[test]
    fn cue_time_rejects_fractional_minutes_and_numeric_notation() {
        for input in ["00:01.5:01", "00:00:1e1", "+00:01", "00:00:1.", "00:00:.1"] {
            assert_eq!(super::time(input), None, "{input}");
        }
        assert_eq!(super::time("01:02:03,125"), Some(3723.125));
        assert_eq!(super::time("00:01.5"), Some(1.5));
    }

    #[test]
    fn shared_han_characters_do_not_pass_japanese_script_hint_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.srt");
        let inspect = |text| {
            std::fs::write(&path, format!("1\n00:00:01,000 --> 00:00:02,000\n{text}")).unwrap();
            super::inspect(serde_json::json!({"subtitle_path":path,"expected_language":"ja"}),
                           &tokio_util::sync::CancellationToken::new()).unwrap()
        };
        let han = inspect("你好");
        assert_eq!(han["text_hints"]["kana_characters"], 0);
        assert!(han["issues"].as_array().unwrap().contains(&serde_json::json!("shared_cjk_script_without_kana")));
        let kana = inspect("こんにちは");
        assert_eq!(kana["text_hints"]["kana_characters"], 5);
        assert!(!kana["issues"].as_array().unwrap().contains(&serde_json::json!("shared_cjk_script_without_kana")));
    }
    use super::*;
    #[test]
    fn rejects_unc_subtitle_paths_before_opening_them() {
        for path in [
            "//example.invalid/share/dialogue.srt",
            r"\\example.invalid\share\dialogue.srt",
        ] {
            assert!(
                read_subtitle(Path::new(path))
                    .err()
                    .unwrap()
                    .contains("no network reads")
            );
        }
    }
    fn inspect_bytes(bytes: &[u8], extension: &str, duration: f64) -> (Value, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(format!("subtitle.{extension}"));
        std::fs::write(&path, bytes).unwrap();
        let value = inspect(json!({"subtitle_path":path,"media_duration_seconds":duration,"expected_language":"ar"}),&CancellationToken::new()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        (value, root)
    }
    #[test]
    fn short_candidate_and_timing_damage_are_hints_not_false_sync_or_language_proof() {
        let text = "1\n00:00:03,000 --> 00:00:04,000\nمرحبا\n\n2\n00:00:01,000 --> 00:00:02,000\nالنص\n\n3\n00:00:01,500 --> 00:00:02,500\nمتداخل\n\n4\n00:00:09,000 --> 00:00:08,000\nتوقيت خاطئ\n";
        let (value, _root) = inspect_bytes(text.as_bytes(), "srt", 1200.0);
        assert_eq!(value["cues"]["valid"], 3);
        assert_eq!(value["cues"]["invalid"], 1);
        assert_eq!(value["cues"]["out_of_order"], 1);
        assert_eq!(value["cues"]["overlapping"], 1);
        assert_eq!(value["timing"]["active_seconds"], 2.5);
        assert!(
            value["issues"]
                .as_array()
                .unwrap()
                .contains(&json!("ends_early_against_supplied_duration"))
        );
        for field in [
            "synchronization_verified",
            "language_verified",
            "translation_quality_verified",
            "completeness_verified",
            "file_modified",
        ] {
            assert_eq!(value[field], false);
        }
    }
    #[test]
    fn ass_styled_overlaps_comments_and_commas_keep_read_only_semantics() {
        let text = "[Script Info]\nTitle: example\n[Events]\nFormat: Layer, Start, End, Style, Text, Name\nComment: 0,0:00:00.00,0:00:01.00,Signs,comment,N\nDialogue: 0,0:00:01.00,0:00:03.00,Signs,{\\an8}لا، تغيير,Name\nDialogue: 1,0:00:02.00,0:00:04.00,Signs,سطر آخر,Name\n[Fonts]\nDialogue: ignored\n";
        let (value, _root) = inspect_bytes(text.as_bytes(), "ass", 5.0);
        assert_eq!(value["cues"]["valid"], 2);
        assert_eq!(value["cues"]["overlapping"], 1);
        assert_eq!(value["cues"]["signs_or_song_style_hints"], 2);
        assert!(value["text_hints"]["arabic_characters"].as_u64().unwrap() > 0);
        assert_eq!(value["timing"]["active_seconds"], 3.0);
        let (cues, invalid) = parse_ass(text).unwrap();
        assert_eq!(invalid, 0);
        assert_eq!(cues[0].text, "{\\an8}لا، تغيير");
    }
    #[test]
    fn utf16_vtt_and_embedded_blank_lines_are_preserved_without_guessing_legacy_encoding() {
        let text = "WEBVTT\r\n\r\nfirst\r\n00:01.000 --> 00:02.500 align:start\r\n<i>مرحبا</i>\r\n\r\nNOTE ignored --> arrow\r\n00:03.000 --> 00:04.000\r\n";
        let mut bytes = vec![0xff, 0xfe];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        let (value, _root) = inspect_bytes(&bytes, "vtt", 3.0);
        assert_eq!(value["encoding"], "utf-16le");
        assert_eq!(value["cues"]["valid"], 1);
        let text = "1\n00:00:01,000 --> 00:00:02,000\nLine one --> direct\n\nLine two\n\n2\n00:00:03,000 --> 00:00:04,000\nLast\n";
        let (cues, _) = parse_srt(text).unwrap();
        assert_eq!(cues.len(), 2);
        assert!(cues[0].text.contains("Line one --> direct\n\nLine two"));
        assert!(!cues[0].text.ends_with('2'));
        assert!(decode(&[0xff]).is_err());
        assert!(decode(&[0xff, 0xfe, 1]).is_err());
        assert_eq!(visible_text("{\\an8}<i>A&amp;B</i>\\NC"), "A&B C");
    }
    #[test]
    fn malformed_empty_mojibake_and_invalid_inputs_are_explicit() {
        let (value, _root) = inspect_bytes(
            "1\n00:99:01,000 --> 00:00:02,000\nBad\n".as_bytes(),
            "srt",
            20.0,
        );
        assert_eq!(value["cues"]["valid"], 0);
        assert_eq!(value["cues"]["invalid"], 1);
        assert_eq!(value["assessment"], "needs_review");
        let (value, _root) = inspect_bytes(
            "1\n00:00:01,000 --> 00:00:02,000\nØ§Ø§Ø§\n".as_bytes(),
            "srt",
            3.0,
        );
        assert!(
            value["issues"]
                .as_array()
                .unwrap()
                .contains(&json!("possible_encoding_damage"))
        );
        for args in [
            json!({"subtitle_path":"https://example.org/a.srt"}),
            json!({"subtitle_path":"relative.srt"}),
            json!({"subtitle_path":"C:/a.srt","media_duration_seconds":0}),
            json!({"subtitle_path":"C:/a.srt","expected_language":"xx"}),
        ] {
            assert!(inspect(args, &CancellationToken::new()).is_err());
        }
    }
}
