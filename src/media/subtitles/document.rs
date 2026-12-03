//! Ordered subtitle cues and their original timestamp spans.
use regex::Regex;
use std::{fs::File, io::Read, ops::Range, path::Path, sync::OnceLock};

pub(super) const MAX_SUBTITLE_BYTES: usize = 8 * 1024 * 1024;
const INVALID_CUES: &str = "No valid subtitle cues, or invalid cue times";

pub(super) fn extension(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "srt" => Some("srt"),
        "ass" => Some("ass"),
        "ssa" => Some("ssa"),
        "vtt" => Some("vtt"),
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub(super) enum Encoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
}

pub(super) fn decode(bytes: &[u8]) -> Result<(String, Encoding), String> {
    if bytes.len() > MAX_SUBTITLE_BYTES {
        return Err("Subtitle exceeds 8 MiB".into());
    }
    if let Some(body) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        return String::from_utf8(body.to_vec())
            .map(|text| (text, Encoding::Utf8Bom))
            .map_err(|_| "Subtitle encoding is invalid".into());
    }
    for (bom, encoding) in [
        (&[0xff, 0xfe][..], Encoding::Utf16Le),
        (&[0xfe, 0xff][..], Encoding::Utf16Be),
    ] {
        if let Some(body) = bytes.strip_prefix(bom) {
            if body.len() % 2 != 0 {
                return Err("Subtitle encoding is invalid".into());
            }
            let units = body.chunks_exact(2).map(|pair| match encoding {
                Encoding::Utf16Le => u16::from_le_bytes([pair[0], pair[1]]),
                _ => u16::from_be_bytes([pair[0], pair[1]]),
            });
            return String::from_utf16(&units.collect::<Vec<_>>())
                .map(|text| (text, encoding))
                .map_err(|_| "Subtitle encoding is invalid".into());
        }
    }
    String::from_utf8(bytes.to_vec())
        .map(|text| (text, Encoding::Utf8))
        .map_err(|_| "Subtitle encoding is invalid".into())
}

pub(super) fn encode(text: &str, encoding: Encoding) -> Vec<u8> {
    match encoding {
        Encoding::Utf8 => text.as_bytes().to_vec(),
        Encoding::Utf8Bom => [b"\xef\xbb\xbf".as_slice(), text.as_bytes()].concat(),
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let mut bytes = match encoding {
                Encoding::Utf16Le => vec![0xff, 0xfe],
                _ => vec![0xfe, 0xff],
            };
            for unit in text.encode_utf16() {
                bytes.extend(match encoding {
                    Encoding::Utf16Le => unit.to_le_bytes(),
                    _ => unit.to_be_bytes(),
                });
            }
            bytes
        }
    }
}

pub(super) fn read(path: &Path) -> Result<(String, Encoding), String> {
    let mut original = Vec::new();
    File::open(path)
        .and_then(|file| {
            file.take(MAX_SUBTITLE_BYTES as u64 + 1)
                .read_to_end(&mut original)
        })
        .map_err(|_| "Could not read subtitle".to_owned())?;
    decode(&original)
}

fn trimmed_range(value: &str) -> (usize, usize) {
    if value.trim().is_empty() {
        return (0, 0);
    }
    let start = value.len() - value.trim_start().len();
    let end = value.trim_end().len();
    (start, end)
}

fn parse_time(value: &str) -> Result<f64, String> {
    let normalized = value.trim().replace(',', ".");
    let parts = normalized.split(':').collect::<Vec<_>>();
    if !(2..=3).contains(&parts.len()) {
        return Err("No valid subtitle cues, or invalid cue times".into());
    }
    let mut total = 0.0;
    for part in parts {
        let part = part
            .parse::<f64>()
            .map_err(|_| "No valid subtitle cues, or invalid cue times")?;
        if !part.is_finite() || part < 0.0 {
            return Err("No valid subtitle cues, or invalid cue times".into());
        }
        total = total * 60.0 + part;
    }
    Ok(total)
}

#[derive(Debug)]
pub(crate) struct TextCue<'a> {
    pub(crate) start: f64,
    pub(crate) end: f64,
    pub(crate) dialogue: &'a str,
    pub(super) start_span: Range<usize>,
    pub(super) end_span: Range<usize>,
}

pub(crate) fn ordered_cues<'a>(text: &'a str, extension: &str) -> Result<Vec<TextCue<'a>>, String> {
    let mut cues = Vec::new();
    if matches!(extension, "ass" | "ssa") {
        let mut in_events = false;
        let mut columns = None;
        let mut line_start = 0;
        for line in text.split_inclusive(['\r', '\n']) {
            let offset = line_start;
            line_start += line.len();
            let line = line.trim_end_matches(['\r', '\n']);
            if line.trim().eq_ignore_ascii_case("[events]") {
                in_events = true;
                columns = None;
            } else if in_events && let Some((kind, values)) = line.split_once(':') {
                if kind.trim().eq_ignore_ascii_case("format") {
                    let fields: Vec<_> = values.split(',').map(str::trim).collect();
                    let find = |label| {
                        fields
                            .iter()
                            .rposition(|field| field.eq_ignore_ascii_case(label))
                    };
                    columns = Some((fields.len(), find("start"), find("end"), find("text")));
                } else if kind.trim().eq_ignore_ascii_case("dialogue")
                    && let Some((count, start, end, dialogue)) = columns
                {
                    let values: Vec<_> = values.splitn(count, ',').collect();
                    let field = |index: Option<usize>| {
                        let i =
                            index.ok_or("ASS Events Format must contain Start, End and Text")?;
                        let value = values
                            .get(i)
                            .ok_or("ASS Dialogue does not match its Events Format")?;
                        let base = offset
                            + kind.len()
                            + 1
                            + values[..i].iter().map(|p| p.len() + 1).sum::<usize>();
                        let (left, right) = trimmed_range(value);
                        Ok::<_, &str>(base + left..base + right)
                    };
                    let dialogue = &text[field(dialogue)?];
                    push(&mut cues, text, field(start)?, field(end)?, dialogue)?;
                }
            }
        }
    } else {
        read_timed_lines(text, extension, &mut cues)?;
    }
    if cues.is_empty() {
        return Err(INVALID_CUES.into());
    }
    Ok(cues)
}

fn read_timed_lines<'a>(
    text: &'a str,
    extension: &str,
    cues: &mut Vec<TextCue<'a>>,
) -> Result<(), String> {
    static TIMES: OnceLock<Regex> = OnceLock::new();
    static NEXT_SRT_INDEX: OnceLock<Regex> = OnceLock::new();
    static VTT_BREAK: OnceLock<Regex> = OnceLock::new();
    let times = TIMES.get_or_init(|| Regex::new(
        r"(?m)^[ \t]*(\d{1,3}:\d{2}(?::\d{2})?[,.]\d{2,3})[ \t]*-->[ \t]*(\d{1,3}:\d{2}(?::\d{2})?[,.]\d{2,3})[^\n]*(?:\n|\z)"
    ).unwrap());
    let next_index = NEXT_SRT_INDEX.get_or_init(|| Regex::new(r"\r?\n[ \t]*\d+[ \t]*$").unwrap());
    let vtt_break = VTT_BREAK.get_or_init(|| Regex::new(r"\r?\n[ \t]*\r?\n").unwrap());
    let mut matches = times.captures_iter(text).peekable();
    while let Some(capture) = matches.next() {
        let next = matches.peek().map(|next| next.get(0).unwrap().start());
        let body = &text[capture.get(0).unwrap().end()..next.unwrap_or(text.len())];
        let dialogue = if extension == "srt" {
            let body = body.trim_end();
            next.and_then(|_| next_index.find(body))
                .map_or(body, |m| &body[..m.start()])
        } else {
            vtt_break.find(body).map_or(body, |m| &body[..m.start()])
        };
        push(
            &mut *cues,
            text,
            capture.get(1).unwrap().range(),
            capture.get(2).unwrap().range(),
            dialogue.trim(),
        )?;
    }
    Ok(())
}

fn push<'a>(
    cues: &mut Vec<TextCue<'a>>,
    text: &str,
    start_span: Range<usize>,
    end_span: Range<usize>,
    dialogue: &'a str,
) -> Result<(), String> {
    if cues.len() == 100_000 {
        return Err("Subtitle contains too many cues".into());
    }
    let start = parse_time(&text[start_span.clone()])?;
    let end = parse_time(&text[end_span.clone()])?;
    if !start.is_finite() || !end.is_finite() || end <= start {
        return Err(INVALID_CUES.into());
    }
    cues.push(TextCue {
        start,
        end,
        dialogue,
        start_span,
        end_span,
    });
    Ok(())
}

pub(super) const INVALID_TRANSFORM: &str = "Invalid transformed cue times";

pub(super) fn retime(
    text: &str,
    cues: &[TextCue<'_>],
    transform: impl Fn(f64) -> f64,
) -> Result<String, String> {
    replace_times(
        text,
        cues.iter()
            .map(|cue| (cue, transform(cue.start), transform(cue.end))),
    )
}

pub(super) fn retime_with_cues(
    text: &str,
    source: &[TextCue<'_>],
    adjusted: &[TextCue<'_>],
) -> Result<String, String> {
    if source.len() != adjusted.len() {
        return Err("Not all subtitle cues could be retimed".into());
    }
    replace_times(
        text,
        source
            .iter()
            .zip(adjusted)
            .map(|(cue, new)| (cue, new.start, new.end)),
    )
}

fn replace_times<'a, 'text: 'a>(
    text: &str,
    edits: impl ExactSizeIterator<Item = (&'a TextCue<'text>, f64, f64)>,
) -> Result<String, String> {
    let mut changes = Vec::with_capacity(edits.len() * 2);
    for (cue, start, end) in edits {
        if !start.is_finite() || !end.is_finite() || start < 0.0 || end <= start {
            return Err(INVALID_TRANSFORM.into());
        }
        for (span, value) in [(&cue.start_span, start), (&cue.end_span, end)] {
            changes.push((span.clone(), format_time(value, &text[span.clone()])?));
        }
    }
    changes.sort_by_key(|(span, _)| span.start);
    let mut adjusted = String::with_capacity(text.len());
    let mut cursor = 0;
    for (span, replacement) in changes {
        if span.start < cursor {
            return Err("Overlapping subtitle timestamp fields".into());
        }
        adjusted.push_str(&text[cursor..span.start]);
        adjusted.push_str(&replacement);
        cursor = span.end;
    }
    adjusted.push_str(&text[cursor..]);
    Ok(adjusted)
}

pub(super) fn format_time(value: f64, template: &str) -> Result<String, String> {
    let separator = if template.contains(',') { ',' } else { '.' };
    let digits = template.rsplit(separator).next().map(str::len).unwrap_or(0);
    let unit = 10_f64.powi(digits as i32);
    if !(2..=3).contains(&digits) && digits != 4 {
        return Err("Unsupported timestamp precision".into());
    }
    let ticks = (value * unit).round_ties_even();
    if !ticks.is_finite() || ticks < 0.0 || ticks > u64::MAX as f64 {
        return Err("Shifted timestamp is outside the supported range".into());
    }
    let mut ticks = ticks as u64;
    let hours = ticks / (3600 * unit as u64);
    ticks %= 3600 * unit as u64;
    let minutes = ticks / (60 * unit as u64);
    ticks %= 60 * unit as u64;
    let seconds = ticks / unit as u64;
    let fraction = ticks % unit as u64;
    if template.matches(':').count() == 1 {
        Ok(format!(
            "{:02}:{:02}{separator}{fraction:0digits$}",
            hours * 60 + minutes,
            seconds
        ))
    } else {
        let width = template.split(':').next().map(str::len).unwrap_or(2);
        Ok(format!(
            "{hours:0width$}:{minutes:02}:{seconds:02}{separator}{fraction:0digits$}"
        ))
    }
}
