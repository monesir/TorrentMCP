use super::Cue;
use std::{io::Read, path::Path, sync::OnceLock};

fn timestamp(value: &str) -> Option<f64> {
    let mut total = 0.0;
    let mut parts = 0;
    for component in value.trim().replace(',', ".").split(':') {
        let number = component.parse::<f64>().ok()?;
        if !number.is_finite() || number < 0.0 || (parts > 0 && number >= 60.0) {
            return None;
        }
        total = total * 60.0 + number;
        parts += 1;
    }
    if (2..=3).contains(&parts) {
        Some(total)
    } else {
        None
    }
}

pub(super) fn read(path: &Path) -> Result<Vec<Cue>, String> {
    if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Err("subtitle_unreadable".into());
    }
    let file = std::fs::File::open(path).map_err(|_| "subtitle_unreadable")?;
    let mut bytes = Vec::new();
    file.take(8 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "subtitle_unreadable")?;
    if bytes.len() > 8 * 1024 * 1024 {
        return Err("subtitle_too_large".into());
    }
    let text = if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        let decoder = if bytes[0] == 0xff {
            encoding_rs::UTF_16LE
        } else {
            encoding_rs::UTF_16BE
        };
        let (text, errors) = decoder.decode_without_bom_handling(&bytes[2..]);
        if errors {
            return Err("subtitle_encoding_invalid".into());
        }
        text.into_owned()
    } else {
        String::from_utf8(bytes).map_err(|_| "subtitle_encoding_invalid")?
    };
    parse(
        &text,
        path.extension().and_then(|s| s.to_str()).unwrap_or(""),
    )
}

pub(super) fn parse(text: &str, extension: &str) -> Result<Vec<Cue>, String> {
    let mut cues = Vec::new();
    match extension.to_ascii_lowercase().as_str() {
        "ass" | "ssa" => {
            let mut fields = None;
            for line in text.lines() {
                let line = line.trim_start_matches('\u{feff}').trim();
                if line.eq_ignore_ascii_case("[events]") {
                    fields = Some(Vec::new());
                } else if line.starts_with('[') {
                    fields = None;
                } else if let Some((kind, value)) = line.split_once(':') {
                    if kind.eq_ignore_ascii_case("format") && fields.is_some() {
                        fields = Some(
                            value
                                .split(',')
                                .map(|s| s.trim().to_ascii_lowercase())
                                .collect::<Vec<_>>(),
                        );
                    } else if kind.eq_ignore_ascii_case("dialogue")
                        && let Some(fields) = &fields
                    {
                        let values = value.splitn(fields.len(), ',').collect::<Vec<_>>();
                        let start = fields
                            .iter()
                            .position(|s| s == "start")
                            .and_then(|i| values.get(i))
                            .and_then(|s| timestamp(s));
                        let end = fields
                            .iter()
                            .position(|s| s == "end")
                            .and_then(|i| values.get(i))
                            .and_then(|s| timestamp(s));
                        push(&mut cues, start, end)?;
                    }
                }
            }
        }
        "srt" | "vtt" => {
            static TIMES: OnceLock<regex::Regex> = OnceLock::new();
            let pattern=TIMES.get_or_init(||regex::Regex::new(r"(?m)^\s*(\d{1,3}:\d{2}(?::\d{2})?[.,]\d{2,3})[ \t]*-->[ \t]*(\d{1,3}:\d{2}(?::\d{2})?[.,]\d{2,3})").unwrap());
            for capture in pattern.captures_iter(text) {
                push(&mut cues, timestamp(&capture[1]), timestamp(&capture[2]))?;
            }
        }
        _ => return Err("unsupported_subtitle_format".into()),
    }
    if cues.is_empty() {
        return Err("subtitle_no_cues".into());
    }
    cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    Ok(cues)
}

fn push(cues: &mut Vec<Cue>, start: Option<f64>, end: Option<f64>) -> Result<(), String> {
    match (start, end) {
        (Some(start), Some(end)) => {
            if start >= end || end > 86400.0 || cues.len() >= 10000 {
                return Err("subtitle_invalid_cues".into());
            }
            cues.push(Cue { start, end });
            Ok(())
        }
        _ => Err("subtitle_invalid_cues".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_srt_ass_and_vtt_times_without_loading_text_into_results() {
        for (extension, text) in [
            ("srt", "1\n00:00:01,000 --> 00:00:02,500\nText\n"),
            ("vtt", "WEBVTT\n\n00:01.000 --> 00:02.500\nText\n"),
            (
                "ass",
                "[Events]\nFormat: Layer, Start, End, Style, Text\nDialogue: 0,0:00:01.00,0:00:02.50,Default,Text with, commas\n",
            ),
        ] {
            let cues = parse(text, extension).unwrap();
            assert_eq!(cues.len(), 1);
            assert_eq!(cues[0].start, 1.0);
            assert_eq!(cues[0].end, 2.5);
        }
        assert!(parse("1\n00:99:01,000 --> 00:99:02,000\nText\n", "srt").is_err());
        assert!(parse("1\n00:00:02,000 --> 00:00:01,000\nText\n", "srt").is_err());
    }
    #[test]
    fn utf16_and_file_size_limits_are_explicit() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("arabic.srt");
        let mut bytes = vec![0xff, 0xfe];
        bytes.extend(
            "1\n00:00:01,000 --> 00:00:02,000\nترجمة\n"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(read(&path).unwrap().len(), 1);
        std::fs::File::create(&path)
            .unwrap()
            .set_len(8 * 1024 * 1024 + 1)
            .unwrap();
        assert_eq!(read(&path).unwrap_err(), "subtitle_too_large");
    }
}
