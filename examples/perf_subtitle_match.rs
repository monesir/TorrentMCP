use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    hint::black_box,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[path = "../src/media/subtitles/matching.rs"]
mod matching;

// The matcher consumes only timed windows and cues in production. The other
// fields allow the implementation's existing tests to compile in this target.
#[derive(Clone, Copy, Debug, Serialize)]
struct Cue {
    start: f64,
    end: f64,
}
#[derive(Clone, Debug, Serialize)]
struct Window {
    start: f64,
    end: f64,
}
#[allow(dead_code)]
#[derive(Clone, Serialize)]
struct SubtitleReferenceSamples {
    evidence_source: &'static str,
    stream_index: u64,
    codec: String,
    language: Option<String>,
    title: Option<String>,
    duration_seconds: f64,
    windows: Vec<Window>,
    cues: Vec<Cue>,
}

fn main() {
    let mode = std::env::args().nth(1).expect("pass offset or drift");
    let repeats: usize = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "12".into())
        .parse()
        .unwrap();
    let scale = match mode.as_str() {
        "offset" => 1.0,
        "drift" => 25.0 / 23.976,
        _ => panic!("unknown mode"),
    };
    let mut seed = 517_u32;
    let mut start = 0.0;
    let cues: Vec<_> = (0..1_000)
        .map(|index| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            start += 0.52 + ((seed >> 16) % 2000) as f64 / 1000.0;
            Cue {
                start,
                end: start + 0.40 + ((index % 11) as f64 * 0.045),
            }
        })
        .collect();
    let candidate: Vec<_> = cues
        .iter()
        .map(|cue| Cue {
            start: cue.start * scale + 5.7,
            end: cue.end * scale + 5.7,
        })
        .collect();
    let windows: Vec<_> = [10.0, 365.0, 715.0, 1060.0, 1330.0]
        .into_iter()
        .map(|start| Window {
            start,
            end: start + 75.0,
        })
        .collect();
    let reference = SubtitleReferenceSamples {
        evidence_source: "synthetic",
        stream_index: 0,
        codec: "ass".into(),
        language: None,
        title: None,
        duration_seconds: 1485.0,
        windows,
        cues,
    };
    let cancel = CancellationToken::new();
    let compare = || {
        matching::compare(
            black_box(&reference),
            black_box(&candidate),
            60.0,
            &cancel,
            tokio::time::Instant::now() + Duration::from_secs(10),
        )
    };
    let report = compare();
    let verdict = if mode == "offset" { "constant_offset" } else { "drift_detected" };
    assert_eq!(report["verdict"], verdict, "{report}");
    let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&report).unwrap()));
    let mut times = Vec::with_capacity(repeats);
    for _ in 0..repeats {
        let begin = Instant::now();
        let report = compare();
        times.push(begin.elapsed().as_nanos());
        black_box(report);
    }
    println!(
        "{}",
        json!({"mode":mode,"rows":reference.cues.len(),"sha256":digest,"nanos":times})
    );
}
