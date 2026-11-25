//! Local subtitle operations over files explicitly chosen by the caller.
use super::{
    document::{encode, extension, ordered_cues, read},
    shift::{default_output, output_parent},
};
use crate::execution::local_job::{self, failure};
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::OnceLock,
};
use tokio_util::sync::CancellationToken;
use unicode_normalization::UnicodeNormalization;

const REPAIR: &str = "subtitle_repair_encoding";
const DEDUPLICATE: &str = "subtitle_deduplicate";

pub(crate) async fn execute(
    operation: &'static str,
    args: Value,
    cancel: CancellationToken,
) -> Value {
    tokio::task::spawn_blocking(move || {
        if cancel.is_cancelled() {
            return json!({"schema_version":1,"state":"cancelled"});
        }
        let Some(args) = args.as_object() else {
            return failure(operation, "ValueError", "Arguments must be an object");
        };
        if operation == REPAIR {
            match repair_request(args) {
                Ok((source, output)) => {
                    local_job::run(operation, &cancel, || repair(&source, &output))
                }
                Err(message) => failure(operation, "ValueError", &message),
            }
        } else {
            match duplicates(args, &cancel) {
                Ok(mut result) => {
                    result["schema_version"] = json!(1);
                    result["operation"] = json!(DEDUPLICATE);
                    result
                }
                Err(message) => failure(operation, "ValueError", &message),
            }
        }
    })
    .await
    .unwrap_or_else(|_| failure(operation, "OSError", "Local subtitle worker failed"))
}

fn repair_request(args: &Map<String, Value>) -> Result<(PathBuf, PathBuf), String> {
    if !args.contains_key("subtitle_path")
        || args
            .keys()
            .any(|key| !matches!(key.as_str(), "subtitle_path" | "output_path"))
    {
        return Err("Missing or unknown operation fields".into());
    }
    let source = args["subtitle_path"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or("subtitle_path must be a nonempty string")?;
    let source = PathBuf::from(source);
    if !source.is_file() {
        return Err("subtitle_path must name an existing local subtitle".into());
    }
    let format = extension(&source).ok_or("Choose a supported text subtitle")?;
    let output = match args.get("output_path") {
        None | Some(Value::Null) => default_output(&source, ".encoding-fixed"),
        Some(Value::String(path)) if !path.trim().is_empty() => PathBuf::from(path),
        _ => return Err("Invalid output_path".into()),
    };
    if output.exists() || !output_parent(&output).is_dir() || extension(&output) != Some(format) {
        return Err("Choose a new output file with the original subtitle extension".into());
    }
    Ok((source, output))
}

fn repair(source: &Path, output: &Path) -> Result<Value, String> {
    let (text, encoding) = read(source)?;
    let recovered = recover(&text)?;
    let format = extension(source).expect("validated subtitle format");
    let before = ordered_cues(&text, format)?;
    let after = ordered_cues(&recovered, format)?;
    if before
        .iter()
        .map(|cue| (cue.start, cue.end))
        .ne(after.iter().map(|cue| (cue.start, cue.end)))
    {
        return Err("Encoding repair changed cue times or count; original preserved".into());
    }
    let corrected = encode(&recovered, encoding);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .and_then(|mut target| target.write_all(&corrected))
        .map_err(|_| "Could not write corrected subtitle")?;
    Ok(
        json!({"state":"completed","success":true,"output_file":output,"original_preserved":true,
        "cue_count":before.len(),"timing_changed":false,"timing_status":"unknown",
        "encoding_status":"repaired_reversible_utf8_mojibake",
        "output_sha256":format!("{:x}", Sha256::digest(&corrected))}),
    )
}

pub(crate) fn diagnose(content: &[u8]) -> Value {
    let can_recover = super::document::decode(content)
        .is_ok_and(|(text, _)| recover(&text).is_ok());
    if can_recover {
        json!({"encoding_status":"suspected_mojibake","encoding_repair_available":true,
            "encoding_warning":"Upstream text appears misdecoded; original bytes preserved. Use subtitle_repair_encoding explicitly to create a corrected copy."})
    } else {
        json!({"encoding_status":"not_verified"})
    }
}

fn recover(text: &str) -> Result<String, String> {
    const MARKERS: &str = "ÃÂØÙÐÑâ";
    const NON_LATIN_BYTES: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž',
        '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}',
        'ž', 'Ÿ',
    ];
    const LOSSLESS: &str = "No lossless UTF-8/Windows-1252 repair is available";
    let markers = |value: &str| value.chars().filter(|c| MARKERS.contains(*c)).count();
    let original_markers = markers(text);
    if original_markers == 0 {
        return Err("No reversible UTF-8 mojibake found".into());
    }
    let bytes = text
        .chars()
        .map(|c| match c as u32 {
            value @ (0..=0x7f | 0xa0..=0xff) => Ok(value as u8),
            _ => NON_LATIN_BYTES
                .iter()
                .position(|ch| *ch == c)
                .map(|index| 0x80 + index as u8)
                .ok_or(LOSSLESS),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let recovered = String::from_utf8(bytes).map_err(|_| LOSSLESS)?;
    if recovered == text || markers(&recovered) >= original_markers {
        return Err("Encoding repair is ambiguous; original preserved".into());
    }
    Ok(recovered)
}

fn duplicates(args: &Map<String, Value>, cancel: &CancellationToken) -> Result<Value, String> {
    if args.len() != 1 || !args.contains_key("paths") {
        return Err("Missing or unknown operation fields".into());
    }
    let invalid = "paths must contain 1..32 existing text subtitles";
    let paths = args["paths"]
        .as_array()
        .filter(|paths| (1..=32).contains(&paths.len()))
        .ok_or(invalid)?;
    let paths = paths
        .iter()
        .map(|path| {
            path.as_str()
                .map(Path::new)
                .filter(|path| path.is_file())
                .ok_or(invalid)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut indices = HashMap::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut files = Vec::new();
    for (index, path) in paths.into_iter().enumerate() {
        if cancel.is_cancelled() {
            return Ok(json!({"state":"cancelled"}));
        }
        let (text, _) = read(path)?;
        let cues = ordered_cues(&text, extension(path).unwrap_or(""))?;
        let mut digest = Sha256::new();
        for (index, cue) in cues.iter().enumerate() {
            if index > 0 {
                digest.update(b"\n");
            }
            digest.update(normalize_dialogue(cue.dialogue));
        }
        let signature = format!("{:x}", digest.finalize());
        let group = *indices.entry(signature.clone()).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[group].push(index);
        files.push(
            json!({"index":index,"path":resolved_path(path)?,"cue_count":cues.len(),
            "dialogue_sha256":signature}),
        );
    }
    groups.retain(|group| group.len() > 1);
    Ok(
        json!({"state":"completed","files":files,"duplicate_groups":groups,
        "files_changed":false,"basis":"Same ordered normalized cue dialogue, timing ignored; no fuzzy deletion",
        "timing_status":"unknown","selection_applied":false}),
    )
}

fn normalize_dialogue(text: &str) -> String {
    static TAGS: OnceLock<Regex> = OnceLock::new();
    let tags = TAGS.get_or_init(|| Regex::new(r"\{[^{}]*\}|<[^<>]*>").unwrap());
    let plain = tags
        .replace_all(text, "")
        .replace("\\N", "\n")
        .replace("\\n", "\n");
    let normalized: String = plain.nfc().collect();
    normalized
        .split(|c: char| c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}'))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn resolved_path(path: &Path) -> Result<String, String> {
    let path = fs::canonicalize(path).map_err(|_| "Could not resolve subtitle path")?;
    let text = path.to_str().ok_or("Could not represent subtitle path")?;
    #[cfg(windows)]
    {
        if let Some(tail) = text.strip_prefix(r"\\?\UNC\") {
            return Ok(format!(r"\\{tail}"));
        }
        if let Some(tail) = text.strip_prefix(r"\\?\") {
            return Ok(tail.into());
        }
    }
    Ok(text.into())
}
