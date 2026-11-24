//! Apply an explicitly requested constant offset without starting Python.
//! Only timestamp tokens are rewritten; every other source byte is retained.
use crate::execution::local_job::{self, failure};
use serde_json::{Map, Value, json};
use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
use super::document::{MAX_SUBTITLE_BYTES, decode};
use super::document::{encode, extension, ordered_cues, read};
const OPERATION: &str = "subtitle_shift";

pub(crate) async fn execute(arguments: Value, cancel: CancellationToken) -> Value {
    tokio::task::spawn_blocking(move || {
        if cancel.is_cancelled() {
            return json!({"schema_version":1,"state":"cancelled"});
        }
        let request = match arguments
            .as_object()
            .ok_or_else(|| "Arguments must be an object".into())
            .and_then(validate)
        {
            Ok(request) => request,
            Err(message) => return failure(OPERATION, "ValueError", &message),
        };
        local_job::run(OPERATION, &cancel, || shift(&request))
    })
    .await
    .unwrap_or_else(|_| failure(OPERATION, "OSError", "Local subtitle worker failed"))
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

fn supported_format() -> String {
    "Use a supported text subtitle".into()
}

pub(super) fn output_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(super) fn default_output(source: &Path, suffix: &str) -> PathBuf {
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();
    let name = format!(
        "{stem}{suffix}.{}",
        source.extension().unwrap_or_default().to_string_lossy()
    );
    source.parent().unwrap_or_else(|| Path::new(".")).join(name)
}

fn shift(request: &ShiftRequest) -> Result<Value, String> {
    let (text, encoding) = read(&request.source)?;
    let extension = extension(&request.source).expect("validated extension");
    let cues = ordered_cues(&text, extension)?;
    let mut changes = Vec::with_capacity(cues.len() * 2);
    for cue in &cues {
        let shifted_start = cue.start + request.offset;
        let shifted_end = cue.end + request.offset;
        if shifted_start < 0.0 || shifted_end <= shifted_start {
            return Err("Offset would produce negative timestamps; choose a matching subtitle instead of dropping cues".into());
        }
        for (span, value) in [
            (&cue.start_span, shifted_start),
            (&cue.end_span, shifted_end),
        ] {
            changes.push((span.clone(), format_time(value, &text[span.clone()])?));
        }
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
        "cue_count":cues.len(),"original_preserved":true,"timing_status":"adjusted_unverified",
        "tool":"torrentx_constant_offset"}))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
