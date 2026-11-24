//! Apply an explicitly requested constant offset without starting Python.
//! Only timestamp tokens are rewritten; every other source byte is retained.
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

const MAX_SUBTITLE_BYTES: usize = 8 * 1024 * 1024;
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

pub(crate) async fn execute(arguments: Value, cancel: CancellationToken) -> Value {
    let signal = cancel.clone();
    tokio::task::spawn_blocking(move || execute_local(arguments, signal))
        .await
        .unwrap_or_else(|_| io_failure("Local subtitle worker failed"))
}

fn execute_local(arguments: Value, cancel: CancellationToken) -> Value {
    let Some(arguments) = arguments.as_object() else {
        return invalid("Arguments must be an object");
    };
    if cancel.is_cancelled() {
        return json!({"schema_version":1,"state":"cancelled"});
    }
    let request = match validate(arguments) {
        Ok(request) => request,
        Err(message) => return invalid(&message),
    };
    let Some(config) = config_directory() else {
        return io_failure("Could not resolve the local configuration directory");
    };
    let job_id = next_job_id();
    let record_path = config
        .join("torrentx-execution")
        .join(format!("{job_id}.json"));
    let pending = json!({"operation":"subtitle_shift","result":{"state":"executing"}});
    if write_record(&record_path, &pending).is_err() {
        return io_failure("Could not create the local execution record");
    }

    let operation = match shift(&request) {
        Ok(result) => result,
        Err(message) => {
            let result = json!({"schema_version":1,"operation":"subtitle_shift","state":"failed",
                "error":{"code":"ValueError","message":message},"job_id":job_id});
            let persisted = write_record(
                &record_path,
                &json!({"operation":"subtitle_shift","result":result}),
            );
            return if persisted.is_err() {
                with_persistence_warning(result)
            } else {
                result
            };
        }
    };
    let mut result = operation;
    result["job_id"] = json!(job_id);
    let record = json!({"operation":"subtitle_shift","result":result});
    if write_record(&record_path, &record).is_err() {
        result["status_persistence_failed"] = json!(true);
    }
    result["schema_version"] = json!(1);
    result["operation"] = json!("subtitle_shift");
    result
}

struct ShiftRequest {
    source: PathBuf,
    output: PathBuf,
    offset: f64,
}

fn validate(arguments: &Map<String, Value>) -> Result<ShiftRequest, String> {
    if arguments.keys().any(|key| {
        !matches!(
            key.as_str(),
            "subtitle_path" | "offset_seconds" | "output_path"
        )
    }) {
        return Err("Unexpected subtitle_shift argument".into());
    }
    let source = arguments
        .get("subtitle_path")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "subtitle_path must name an existing subtitle".to_owned())?;
    if !source.is_file() {
        return Err("subtitle_path must name an existing subtitle".into());
    }
    let source_extension = extension(&source).ok_or_else(supported_format)?;
    let offset = arguments
        .get("offset_seconds")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && value.abs() <= 3600.0)
        .ok_or_else(|| {
            "offset_seconds must be a finite number between -3600 and 3600".to_owned()
        })?;
    let output = match arguments.get("output_path") {
        None | Some(Value::Null) => default_output(&source, ".shifted"),
        Some(Value::String(path)) if !path.is_empty() => PathBuf::from(path),
        _ => return Err("Invalid output_path".into()),
    };
    if output.exists()
        || !output_parent(&output).is_dir()
        || extension(&output) != Some(source_extension)
    {
        return Err("Choose a new output file preserving the subtitle extension".into());
    }
    Ok(ShiftRequest {
        source,
        output,
        offset,
    })
}

fn extension(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "srt" => Some("srt"),
        "ass" => Some("ass"),
        "ssa" => Some("ssa"),
        "vtt" => Some("vtt"),
        _ => None,
    }
}

fn supported_format() -> String {
    "Use a supported text subtitle".into()
}

fn output_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn default_output(source: &Path, suffix: &str) -> PathBuf {
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();
    let name = format!(
        "{stem}{suffix}.{}",
        source.extension().unwrap_or_default().to_string_lossy()
    );
    source.parent().unwrap_or_else(|| Path::new(".")).join(name)
}

#[derive(Clone, Copy)]
enum Encoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
}

fn decode(bytes: &[u8]) -> Result<(String, Encoding), String> {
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

fn encode(text: &str, encoding: Encoding) -> Vec<u8> {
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

fn shift(request: &ShiftRequest) -> Result<Value, String> {
    let mut original = Vec::new();
    fs::File::open(&request.source)
        .and_then(|file| {
            file.take(MAX_SUBTITLE_BYTES as u64 + 1)
                .read_to_end(&mut original)
        })
        .map_err(|_| "Could not read subtitle".to_owned())?;
    let (text, encoding) = decode(&original)?;
    let extension = extension(&request.source).expect("validated extension");
    let timestamps = timestamp_spans(&text, extension)?;
    if timestamps.is_empty() {
        return Err("No valid subtitle cues, or invalid cue times".into());
    }
    let mut changes = Vec::with_capacity(timestamps.len() * 2);
    for (start, end) in &timestamps {
        let start_value = parse_time(&text[start.clone()])?;
        let end_value = parse_time(&text[end.clone()])?;
        let shifted_start = start_value + request.offset;
        let shifted_end = end_value + request.offset;
        if start_value < 0.0 || end_value <= start_value {
            return Err("No valid subtitle cues, or invalid cue times".into());
        }
        if shifted_start < 0.0 || shifted_end <= shifted_start {
            return Err("Offset would produce negative timestamps; choose a matching subtitle instead of dropping cues".into());
        }
        changes.push((
            start.clone(),
            format_time(shifted_start, &text[start.clone()])?,
        ));
        changes.push((end.clone(), format_time(shifted_end, &text[end.clone()])?));
    }
    changes.sort_by_key(|(range, _)| range.start);
    let mut adjusted = String::with_capacity(text.len());
    let mut cursor = 0;
    for (range, replacement) in changes {
        adjusted.push_str(&text[cursor..range.start]);
        adjusted.push_str(&replacement);
        cursor = range.end;
    }
    adjusted.push_str(&text[cursor..]);
    let bytes = encode(&adjusted, encoding);
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&request.output)
        .map_err(|_| "Choose a new output file preserving the subtitle extension".to_owned())?;
    output
        .write_all(&bytes)
        .map_err(|_| "Could not write shifted subtitle".to_owned())?;
    Ok(json!({"state":"completed","success":true,
        "output_file":request.output.to_string_lossy(),"offset_seconds":request.offset,
        "cue_count":timestamps.len(),"original_preserved":true,"timing_status":"adjusted_unverified",
        "tool":"torrentx_constant_offset"}))
}

fn timestamp_spans(
    text: &str,
    extension: &str,
) -> Result<Vec<(std::ops::Range<usize>, std::ops::Range<usize>)>, String> {
    let mut spans = Vec::new();
    if matches!(extension, "ass" | "ssa") {
        let mut fields: Option<Vec<String>> = None;
        for (line_start, line) in text.split_inclusive(['\n', '\r']).scan(0, |offset, line| {
            let start = *offset;
            *offset += line.len();
            Some((start, line))
        }) {
            let content = line.trim_end_matches(['\r', '\n']);
            if content.trim().eq_ignore_ascii_case("[events]") {
                fields = Some(Vec::new());
                continue;
            }
            let Some((kind, value)) = content.split_once(':') else {
                continue;
            };
            if kind.trim().eq_ignore_ascii_case("format") && fields.is_some() {
                fields = Some(
                    value
                        .split(',')
                        .map(|part| part.trim().to_ascii_lowercase())
                        .collect(),
                );
                continue;
            }
            if !kind.trim().eq_ignore_ascii_case("dialogue") {
                continue;
            }
            let Some(fields) = fields.as_ref() else {
                continue;
            };
            let values = split_ass_fields(value, fields.len());
            let mut start_span = None;
            let mut end_span = None;
            for field in ["start", "end"] {
                let position = fields
                    .iter()
                    .position(|entry| entry == field)
                    .ok_or_else(|| "ASS Events Format must contain Start and End".to_owned())?;
                let field_value = values
                    .get(position)
                    .ok_or_else(|| "ASS Dialogue does not match its Events Format".to_owned())?;
                let (left, right) = trimmed_range(field_value);
                let begin = line_start
                    + kind.len()
                    + 1
                    + values[..position]
                        .iter()
                        .map(|part| part.len() + 1)
                        .sum::<usize>()
                    + left;
                let span = begin..begin + right - left;
                if field == "start" {
                    start_span = Some(span);
                } else {
                    end_span = Some(span);
                }
            }
            spans.push((
                start_span.ok_or_else(|| "ASS Events Format must contain Start".to_owned())?,
                end_span.ok_or_else(|| "ASS Events Format must contain End".to_owned())?,
            ));
        }
    } else {
        static TIMESTAMPS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let pattern = TIMESTAMPS.get_or_init(|| regex::Regex::new(
            r"(?m)^[ \t]*(\d{1,3}:\d{2}(?::\d{2})?[,.]\d{2,3})[ \t]*-->[ \t]*(\d{1,3}:\d{2}(?::\d{2})?[,.]\d{2,3})[^\r\n]*"
        ).expect("timestamp pattern"));
        for capture in pattern.captures_iter(text) {
            let start = capture.get(1).unwrap();
            let end = capture.get(2).unwrap();
            spans.push((start.start()..start.end(), end.start()..end.end()));
        }
    }
    if spans.len() > 100_000 {
        return Err("Subtitle contains too many cues".into());
    }
    Ok(spans)
}

fn split_ass_fields(value: &str, field_count: usize) -> Vec<&str> {
    if field_count == 0 {
        return Vec::new();
    }
    let mut fields = Vec::with_capacity(field_count);
    let mut remaining = value;
    for _ in 1..field_count {
        let Some((field, rest)) = remaining.split_once(',') else {
            fields.push(remaining);
            return fields;
        };
        fields.push(field);
        remaining = rest;
    }
    fields.push(remaining);
    fields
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

fn format_time(value: f64, template: &str) -> Result<String, String> {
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

fn config_directory() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("TORRENTX_CONFIG_DIR") {
        return Some(path.into());
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
    Some(PathBuf::from(home).join(".gemini/config"))
}

fn next_job_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let mut digest = Sha256::new();
    digest.update(nanos.to_le_bytes());
    digest.update(std::process::id().to_le_bytes());
    digest.update(sequence.to_le_bytes());
    format!("{:x}", digest.finalize())[..32].to_owned()
}

fn write_record(path: &Path, record: &Value) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("missing record directory"))?;
    fs::create_dir_all(parent)?;
    let temporary = path.with_extension(format!("{}.tmp", next_job_id()));
    let bytes = serde_json::to_vec_pretty(record).map_err(std::io::Error::other)?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temporary, path)
}

fn invalid(message: &str) -> Value {
    json!({"schema_version":1,"operation":"subtitle_shift","state":"failed","error":{"code":"ValueError","message":message}})
}

fn io_failure(message: &str) -> Value {
    json!({"schema_version":1,"operation":"subtitle_shift","state":"failed","error":{"code":"OSError","message":message}})
}

fn with_persistence_warning(mut result: Value) -> Value {
    result["status_persistence_failed"] = json!(true);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(source: &Path, output: &Path, offset: f64) -> ShiftRequest {
        ShiftRequest {
            source: source.into(),
            output: output.into(),
            offset,
        }
    }

    #[test]
    fn shifts_only_timestamps_and_preserves_arabic_bom_crlf_and_ass_styles() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("chosen.srt");
        let output = dir.path().join("shifted.srt");
        let original = "\u{feff}1\r\n00:00:10,000 --> 00:00:12,000 X1:1\r\nمرحبا\r\n".as_bytes();
        fs::write(&source, original).unwrap();
        shift(&request(&source, &output, 2.5)).unwrap();
        assert_eq!(
            fs::read(&output).unwrap(),
            "\u{feff}1\r\n00:00:12,500 --> 00:00:14,500 X1:1\r\nمرحبا\r\n".as_bytes()
        );
        assert_eq!(fs::read(&source).unwrap(), original);

        let ass = dir.path().join("styled.ass");
        let ass_out = dir.path().join("styled-shifted.ass");
        fs::write(&ass, "[Script Info]\r\nTitle: preserve\r\n[Events]\r\nFormat: Layer, Start, End, Style, Text\r\nDialogue: 0,0:00:10.00,0:00:12.00,Default,مرحبا, مع فاصلة\r\n").unwrap();
        shift(&request(&ass, &ass_out, -1.0)).unwrap();
        assert_eq!(
            fs::read_to_string(ass_out).unwrap(),
            "[Script Info]\r\nTitle: preserve\r\n[Events]\r\nFormat: Layer, Start, End, Style, Text\r\nDialogue: 0,0:00:09.00,0:00:11.00,Default,مرحبا, مع فاصلة\r\n"
        );
    }

    #[test]
    fn preserves_utf16_encoding_and_rejects_negative_time_and_existing_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("utf16.srt");
        let output = dir.path().join("utf16-shifted.srt");
        let mut bytes = vec![0xfe, 0xff];
        bytes.extend(
            "1\n00:00:10,000 --> 00:00:12,000\nترجمة\n"
                .encode_utf16()
                .flat_map(u16::to_be_bytes),
        );
        fs::write(&source, &bytes).unwrap();
        shift(&request(&source, &output, 1.0)).unwrap();
        assert!(fs::read(&output).unwrap().starts_with(&[0xfe, 0xff]));
        let decoded = decode(&fs::read(&output).unwrap()).unwrap().0;
        assert!(decoded.contains("00:00:11,000 --> 00:00:13,000"));
        assert!(shift(&request(&source, &dir.path().join("negative.srt"), -11.0)).is_err());
        assert!(shift(&request(&source, &output, 1.0)).is_err());
        assert_eq!(fs::read(&source).unwrap(), bytes);
    }

    #[test]
    fn reordered_ass_fields_relative_paths_and_blank_times_are_safe() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("reordered.ass");
        let output = dir.path().join("out.ass");
        let text = "[Events]\rFormat: Layer, End, Start, Style, Text\rDialogue: 0,0:00:12.00,0:00:10.00,Default,Arabic, commas\r";
        fs::write(&source, text).unwrap();
        shift(&request(&source, &output, 1.0)).unwrap();
        assert_eq!(
            fs::read_to_string(&output).unwrap(),
            text.replace("0:00:12.00", "0:00:13.00")
                .replace("0:00:10.00", "0:00:11.00")
        );
        assert_eq!(output_parent(Path::new("chosen.srt")), Path::new("."));
        fs::write(&source, text.replace("0:00:10.00", "   ")).unwrap();
        assert!(shift(&request(&source, &dir.path().join("blank.ass"), 0.0)).is_err());
        assert!(format_time(1.0, "1:02:03").is_err());
    }

    #[test]
    fn rejects_reversed_times_before_any_new_file_and_bounds_source_reads() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("bad.srt");
        let output = dir.path().join("out.srt");
        fs::write(&source, "1\n00:00:12,000 --> 00:00:10,000\ntext\n").unwrap();
        assert!(shift(&request(&source, &output, 0.0)).is_err());
        assert!(!output.exists());
        fs::File::create(&source)
            .unwrap()
            .set_len(MAX_SUBTITLE_BYTES as u64 + 1)
            .unwrap();
        assert_eq!(
            shift(&request(&source, &output, 0.0)).unwrap_err(),
            "Subtitle exceeds 8 MiB"
        );
        assert!(!output.exists());
    }

    #[test]
    fn uses_python_compatible_rounding_and_format_precision() {
        assert_eq!(
            format_time(1.2345, "00:00:00,0000").unwrap(),
            "00:00:01,2345"
        );
        assert_eq!(format_time(1.2355, "00:00:00.000").unwrap(), "00:00:01.236");
        assert_eq!(format_time(65.0, "00:00.000").unwrap(), "01:05.000");
    }
}
