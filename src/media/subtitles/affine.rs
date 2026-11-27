//! Whole-reference uniform FPS correction for explicitly selected local subtitles.
use super::{
    document::{TextCue, encode, extension, ordered_cues, read, retime},
    shift::{default_output, output_parent},
};
use crate::execution::local_job;
use serde_json::{Map, Value, json};
use std::{
    fs::OpenOptions,
    io::Write,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

const OPERATION: &str = "subtitle_sync";
const TOOL: &str = "torrentx_verified_affine";
const RESIDUAL_LIMIT: f64 = 0.002;
const SCALES: [f64; 6] = [
    24.0 / 25.0,
    25.0 / 24.0,
    (24000.0 / 1001.0) / 25.0,
    25.0 / (24000.0 / 1001.0),
    1000.0 / 1001.0,
    1001.0 / 1000.0,
];

struct Request {
    candidate: PathBuf,
    reference: PathBuf,
    output: PathBuf,
    deadline: Instant,
}

impl Request {
    fn parse(args: &Map<String, Value>) -> Option<Self> {
        if args.keys().any(|key| {
            !matches!(
                key.as_str(),
                "subtitle_path"
                    | "reference_subtitle_path"
                    | "output_path"
                    | "tool"
                    | "timeout_seconds"
            )
        }) || args
            .get("tool")
            .is_some_and(|value| value.as_str() != Some("auto"))
        {
            return None;
        }
        let timeout = match args.get("timeout_seconds") {
            None => 540,
            Some(value) => value.as_u64().filter(|value| (1..=540).contains(value))?,
        };
        let candidate = PathBuf::from(
            args.get("subtitle_path")?
                .as_str()
                .filter(|path| !path.trim().is_empty())?,
        );
        let reference = PathBuf::from(
            args.get("reference_subtitle_path")?
                .as_str()
                .filter(|path| !path.trim().is_empty())?,
        );
        let output = match args.get("output_path") {
            None | Some(Value::Null) => default_output(&candidate, ".synced"),
            Some(value) => PathBuf::from(value.as_str().filter(|path| !path.trim().is_empty())?),
        };
        if extension(&output) != Some(extension(&candidate)?) {
            return None;
        }
        Some(Self {
            candidate,
            reference,
            output,
            deadline: Instant::now() + Duration::from_secs(timeout),
        })
    }
}

pub(crate) async fn try_sync(
    args: &Map<String, Value>,
    cancel: &CancellationToken,
) -> Option<Value> {
    let request = Request::parse(args)?;
    let deadline = request.deadline;
    let prep = tokio::task::spawn_blocking(move || {
        let prepared = prepare(&request)?;
        Some((request, prepared))
    });
    // Only read in this stage. If disk I/O stalls, fallback can proceed without
    // a racing native worker that could publish to the same destination.
    let (request, (data, result)) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Some(json!({"state":"cancelled"})),
        result = tokio::time::timeout(Duration::from_millis(250), prep) => result.ok()?.ok()??,
    };
    let signal = cancel.clone();
    let result = tokio::task::spawn_blocking(move || {
        if signal.is_cancelled() {
            return json!({"state":"cancelled"});
        }
        if Instant::now() >= deadline {
            return json!({"schema_version":1,"operation":OPERATION,"state":"failed",
                "error":{"code":"sync_timeout","message":"Shared synchronization deadline expired"}});
        }
        local_job::run(OPERATION, &signal, || {
            if signal.is_cancelled() {
                return Ok(json!({"state":"cancelled"}));
            }
            if Instant::now() >= deadline {
                return Ok(json!({"state":"failed","error":{"code":"sync_timeout","message":"Shared synchronization deadline expired"}}));
            }
            OpenOptions::new().write(true).create_new(true).open(&request.output)
                .and_then(|mut file| file.write_all(&data))
                .map_err(|_| "Could not publish a new synchronized subtitle")?;
            Ok(result)
        })
    }).await;
    Some(result.unwrap_or_else(|_| {
        local_job::failure(OPERATION, "OSError", "Local subtitle worker failed")
    }))
}

#[derive(Debug)]
struct Model {
    scale: f64,
    offset: f64,
    residual: f64,
}

fn boundaries<'a>(cues: &'a [TextCue<'_>]) -> impl Iterator<Item = f64> + 'a {
    cues.iter().flat_map(|cue| [cue.start, cue.end])
}

fn fit(reference: &[TextCue<'_>], candidate: &[TextCue<'_>]) -> Option<Model> {
    if reference.len() != candidate.len() || !(24..=10_000).contains(&reference.len()) {
        return None;
    }
    for cues in [reference, candidate] {
        if cues.last()?.end - cues.first()?.start < 120.0
            || cues.windows(2).any(|pair| pair[1].start < pair[0].start)
        {
            return None;
        }
    }
    let count = (reference.len() * 2) as f64;
    let source_mean = boundaries(candidate).sum::<f64>() / count;
    let target_mean = boundaries(reference).sum::<f64>() / count;
    let variance = boundaries(candidate)
        .map(|x| (x - source_mean).powi(2))
        .sum::<f64>();
    let pairs = || boundaries(candidate).zip(boundaries(reference));
    let slope = pairs()
        .map(|(x, y)| (x - source_mean) * (y - target_mean))
        .sum::<f64>()
        / variance;
    let scale = SCALES
        .into_iter()
        .min_by(|a, b| (a - slope).abs().total_cmp(&(b - slope).abs()))?;
    if !slope.is_finite() || (scale - slope).abs() > 0.000002 {
        return None;
    }
    let mut offsets: Vec<_> = pairs().map(|(x, y)| y - scale * x).collect();
    offsets.sort_by(f64::total_cmp);
    let middle = offsets.len() / 2;
    let offset = (offsets[middle - 1] + offsets[middle]) / 2.0;
    let residual = pairs()
        .map(|(x, y)| (scale * x + offset - y).abs())
        .fold(0.0, f64::max);
    if !offset.is_finite() || offset.abs() > 120.0 || residual > RESIDUAL_LIMIT {
        return None;
    }
    Some(Model {
        scale,
        offset,
        residual,
    })
}

fn onset_windows(reference: &[TextCue<'_>], candidate: &[TextCue<'_>]) -> Option<Vec<Value>> {
    let first = reference.first()?.start;
    let span = (reference.last()?.start - first) / 3.0;
    if span < 10.0 {
        return None;
    }
    let starts: Vec<_> = candidate.iter().map(|cue| cue.start).collect();
    let mut windows = Vec::new();
    for index in 0..3 {
        let low = first + index as f64 * span;
        let high = low + span;
        let end = high + if index == 2 { 1.0 } else { 0.0 };
        let times = reference
            .iter()
            .map(|cue| cue.start)
            .filter(|&time| time >= low && time < end)
            .collect::<Vec<_>>();
        if times.len() < 4 {
            return None;
        }
        let fraction = |offset: f64| {
            let hits = times
                .iter()
                .filter(|&&time| {
                    let pos = starts.partition_point(|&start| start < time - offset);
                    starts
                        .get(pos)
                        .into_iter()
                        .chain(pos.checked_sub(1).and_then(|i| starts.get(i)))
                        .any(|&start| (start + offset - time).abs() <= 0.35)
                })
                .count();
            hits as f64 / times.len() as f64
        };
        let score = fraction(0.0);
        let competing = [-30., -10., -3., -1., 1., 3., 10., 30.]
            .into_iter()
            .map(fraction)
            .fold(0.0, f64::max);
        if score < 0.7 || score - competing < 0.1 {
            return None;
        }
        windows.push(json!({"start":low,"end":high,"cues":times.len(),
            "onset_match_fraction":score,"alternative_margin":score-competing}));
    }
    Some(windows)
}

fn prepare(request: &Request) -> Option<(Vec<u8>, Value)> {
    if !request.candidate.is_file()
        || !request.reference.is_file()
        || request.output.exists()
        || !output_parent(&request.output).is_dir()
    {
        return None;
    }
    let format = extension(&request.candidate)?;
    let reference_format = extension(&request.reference).unwrap_or("");
    let (original, encoding) = read(&request.candidate).ok()?;
    let (reference, _) = read(&request.reference).ok()?;
    let input = ordered_cues(&original, format).ok()?;
    let reference = ordered_cues(&reference, reference_format).ok()?;
    let model = fit(&reference, &input)?;
    let adjusted = retime(&original, &input, |value| {
        value * model.scale + model.offset
    })
    .ok()?;
    let final_cues = ordered_cues(&adjusted, format).ok()?;
    if final_cues.len() != reference.len()
        || input
            .iter()
            .zip(&final_cues)
            .any(|(a, b)| a.dialogue != b.dialogue)
    {
        return None;
    }
    // Onset ambiguity must be checked using the serialized timestamps too.
    if final_cues
        .windows(2)
        .any(|pair| pair[1].start < pair[0].start)
    {
        return None;
    }
    let residual = boundaries(&final_cues)
        .zip(boundaries(&reference))
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f64::max);
    if residual > RESIDUAL_LIMIT + 1e-9 {
        return None;
    }
    let windows = onset_windows(&reference, &final_cues)?;
    let rounded_ms = |value: f64| (value * 10_000_000.0).round_ties_even() / 10_000.0;
    let count = final_cues.len();
    let verification = json!({
        "verdict":"compatible_samples","windows":windows,"whole_track_verified":false,
        "basis":"Three reference onset windows; score is not a verified dialogue percentage",
        "every_parsed_boundary_checked":true,"paired_cues":count,"max_boundary_residual_ms":rounded_ms(residual),
        "boundary_basis":"All ordered starts and ends in the supplied reference; not reference completeness or text quality"
    });
    let result = json!({
        "success":true,"state":"completed","output_file":request.output,
        "tool":TOOL,"reference_kind":"subtitle","reference_scope":"whole_reference",
        "original_preserved":true,"cue_count":count,"timing_status":"compatible_samples",
        "whole_track_verified":false,"verification":verification,
        "affine_model":{"scale":model.scale,"offset_seconds":model.offset,"cue_pairs":count,
            "max_boundary_residual_ms":rounded_ms(model.residual)},
        "attempts":[{"tool":TOOL,"state":"completed","verification":verification}]
    });
    Some((encode(&adjusted, encoding), result))
}
