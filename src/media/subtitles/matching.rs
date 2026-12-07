//! Match speech intervals and cue onsets together; ambiguous timing remains unknown.
use super::{Cue, SubtitleReferenceSamples, Window};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct Fit {
    offset: f64,
    score: f64,
    margin: f64,
    matched: usize,
    reference_count: usize,
}

fn merge_into(merged: &mut Vec<Cue>, cues: impl Iterator<Item = Cue>) {
    merged.clear();
    for cue in cues {
        if let Some(last) = merged.last_mut()
            && cue.start <= last.end
        {
            last.end = last.end.max(cue.end);
        } else {
            merged.push(cue);
        }
    }
}

fn clip(cue: Cue, window: &Window) -> Cue {
    Cue {
        start: cue.start.max(window.start),
        end: cue.end.min(window.end),
    }
}

fn length(cues: &[Cue]) -> f64 {
    cues.iter().map(|cue| cue.end - cue.start).sum()
}

struct SampleWindow<'a> {
    window: &'a Window,
    onsets: Vec<Cue>,
    intervals: Vec<Cue>,
    duration: f64,
}

impl<'a> SampleWindow<'a> {
    fn new(window: &'a Window, cues: &[Cue]) -> Self {
        let onsets = cues
            .iter()
            .copied()
            .filter(|cue| cue.start >= window.start && cue.start < window.end)
            .collect::<Vec<_>>();
        let mut intervals = Vec::new();
        merge_into(
            &mut intervals,
            onsets
                .iter()
                .copied()
                .filter(|cue| cue.end > window.start)
                .map(|cue| clip(cue, window)),
        );
        let duration = length(&intervals);
        Self {
            window,
            onsets,
            intervals,
            duration,
        }
    }
}

fn score(
    reference: &SampleWindow<'_>,
    candidate: &[Cue],
    offset: f64,
    intervals: &mut Vec<Cue>,
) -> (f64, usize) {
    let window = reference.window;
    merge_into(
        intervals,
        candidate
            .iter()
            .map(|c| Cue {
                start: c.start + offset,
                end: c.end + offset,
            })
            .filter(|c| c.start < window.end && c.end > window.start)
            .map(|cue| clip(cue, window)),
    );
    let a = &reference.intervals;
    let b = intervals.as_slice();
    let total = reference.duration + length(b);
    if total <= 0.0 {
        return (0.0, 0);
    }
    let (mut i, mut j, mut overlap) = (0, 0, 0.0);
    while i < a.len() && j < b.len() {
        overlap += (a[i].end.min(b[j].end) - a[i].start.max(b[j].start)).max(0.0);
        if a[i].end < b[j].end {
            i += 1;
        } else {
            j += 1;
        }
    }
    // One-to-one onset matches suppress false matches from dense, continuous tracks.
    let first = candidate.partition_point(|cue| cue.start + offset < window.start);
    let last = candidate.partition_point(|cue| cue.start + offset < window.end);
    let starts = &candidate[first..last];
    let reference = &reference.onsets;
    let (mut i, mut j, mut hits) = (0, 0, 0);
    while i < reference.len() && j < starts.len() {
        let delta = reference[i].start - (starts[j].start + offset);
        if delta.abs() <= 0.35 {
            hits += 1;
            i += 1;
            j += 1;
        } else if delta < 0.0 {
            i += 1;
        } else {
            j += 1;
        }
    }
    let onset = 2.0 * hits as f64 / (reference.len() + starts.len()).max(1) as f64;
    (0.45 * (2.0 * overlap / total) + 0.55 * onset, hits)
}

fn fit(reference: &SampleWindow<'_>, all: &[Cue], scale: f64, max_offset: f64) -> Option<Fit> {
    // Sparse windows cannot establish compatibility, but must still be checked
    // for contradictions instead of silently disappearing from the decision.
    if reference.onsets.len() < 2 {
        return None;
    }
    let window = reference.window;
    let low = all.partition_point(|c| c.start * scale < window.start - max_offset - 120.0);
    let high = all.partition_point(|c| c.start * scale <= window.end + max_offset);
    if high - low > 1000 || reference.onsets.len() > 300 {
        return None;
    }
    let candidate = all[low..high]
        .iter()
        .map(|c| Cue {
            start: c.start * scale,
            end: c.end * scale,
        })
        .collect::<Vec<_>>();
    // Both onset lists are ordered. Keep the candidate range that can
    // vote for a permitted offset and count in the bounded 100 ms bins.
    let bin_limit = (max_offset * 10.0).round() as i32;
    let mut votes = vec![0; (2 * bin_limit + 1) as usize];
    let (mut first, mut last) = (0, 0);
    for r in &reference.onsets {
        while first < candidate.len() && r.start - candidate[first].start > max_offset {
            first += 1;
        }
        last = last.max(first);
        while last < candidate.len() && r.start - candidate[last].start >= -max_offset {
            last += 1;
        }
        for c in &candidate[first..last] {
            let bin = ((r.start - c.start) * 10.0).round() as i32;
            votes[(bin + bin_limit) as usize] += 1;
        }
    }
    let mut peaks = votes
        .into_iter()
        .enumerate()
        .filter(|&(_, count)| count > 0)
        .map(|(index, count)| (index as i32 - bin_limit, count))
        .collect::<Vec<_>>();
    peaks.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.abs().cmp(&b.0.abs()))
            .then_with(|| a.0.cmp(&b.0))
    });
    peaks.truncate(24);
    if !peaks.iter().any(|(bin, _)| *bin == 0) {
        peaks.push((0, 0));
    }
    let mut intervals = Vec::new();
    let mut fits = peaks
        .into_iter()
        .map(|(bin, _)| {
            let offset = bin as f64 / 10.0;
            let (score, matched) = score(reference, &candidate, offset, &mut intervals);
            Fit {
                offset,
                score,
                matched,
                margin: 0.0,
                reference_count: reference.onsets.len(),
            }
        })
        .collect::<Vec<_>>();
    fits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.offset.abs().total_cmp(&b.offset.abs()))
    });
    let mut best = fits.first()?.clone();
    let runner = fits
        .iter()
        .filter(|fit| (fit.offset - best.offset).abs() > 1.0)
        .map(|fit| fit.score)
        .fold(0.0, f64::max);
    best.margin = best.score - runner;
    Some(best)
}

pub(super) fn compare(
    reference: &SubtitleReferenceSamples,
    candidate: &[Cue],
    max_offset: f64,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
) -> Value {
    let scales = [
        1.0,
        24.0 / 25.0,
        25.0 / 24.0,
        23976.0 / 24000.0,
        24000.0 / 23976.0,
        23976.0 / 25000.0,
        25000.0 / 23976.0,
    ];
    let mut hypotheses = Vec::new();
    let windows = reference
        .windows
        .iter()
        .map(|window| SampleWindow::new(window, &reference.cues))
        .collect::<Vec<_>>();
    for scale in scales {
        let mut fits = Vec::new();
        for window in &windows {
            if cancel.is_cancelled() || tokio::time::Instant::now() >= deadline {
                return json!({"verdict":"uncertain","reason":"comparison_deadline",
                    "requires_full_reference":true,"recommended_action":"extract_reference_then_sync","timing_verified":false});
            }
            if let Some(fit) = fit(window, candidate, scale, max_offset) {
                fits.push((window.window, fit));
            }
        }
        let good = fits
            .iter()
            .filter(|(_, f)| f.score >= 0.70 && f.margin >= 0.08 && f.matched >= 5)
            .collect::<Vec<_>>();
        if good.len() < 2 {
            continue;
        }
        let minimum = good
            .iter()
            .map(|(_, f)| f.offset)
            .fold(f64::INFINITY, f64::min);
        let maximum = good
            .iter()
            .map(|(_, f)| f.offset)
            .fold(f64::NEG_INFINITY, f64::max);
        let mean = good.iter().map(|(_, f)| f.score).sum::<f64>() / good.len() as f64;
        // Two dense windows establish a hypothesis; EVERY requested window must
        // independently support it, including sparse late dialogue windows.
        let contradictory = fits.iter().any(|(_, f)| {
            f.score < 0.70
                || f.margin < 0.08
                || f.matched < f.reference_count.min(5)
                || f.offset < minimum - 0.5
                || f.offset > maximum + 0.5
        });
        let complete_coverage = fits.len() == reference.windows.len();
        let stable = complete_coverage && maximum - minimum <= 0.5 && !contradictory;
        hypotheses.push((stable, mean, scale, fits));
    }
    hypotheses.sort_by(|a, b| {
        b.0.cmp(&a.0).then_with(|| {
            // Prefer scale 1 when scores are essentially equal; never invent FPS drift.
            let aa = a.1 - if a.2 == 1.0 { 0.0 } else { 0.02 };
            let bb = b.1 - if b.2 == 1.0 { 0.0 } else { 0.02 };
            bb.total_cmp(&aa)
        })
    });
    let Some((stable, mean, scale, fits)) = hypotheses.first() else {
        return json!({"verdict":"uncertain","reason":"insufficient_or_ambiguous_timing","candidate_cues":candidate.len(),
            "requires_full_reference":true,"recommended_action":"extract_reference_then_sync","timing_verified":false});
    };
    let offset = fits.iter().map(|(_, f)| f.offset).sum::<f64>() / fits.len() as f64;
    let complete_coverage = fits.len() == reference.windows.len();
    let verdict = if !complete_coverage {
        "uncertain"
    } else if !stable {
        "inconsistent_samples"
    } else if *scale != 1.0 {
        "drift_detected"
    } else if offset.abs() <= 0.45 {
        "compatible_samples"
    } else {
        "constant_offset"
    };
    let requires_full_reference = !stable || *scale != 1.0;
    json!({"verdict":verdict,"reason":if complete_coverage{"timing_samples_only"}else{"incomplete_sample_coverage"},"candidate_cues":candidate.len(),"score":mean,"time_scale":scale,
        "requires_full_reference":requires_full_reference,
        "recommended_action":if requires_full_reference{"extract_reference_then_sync"}else if verdict=="constant_offset"{"shift_then_compare"}else{"keep_candidate"},
        "requested_windows":reference.windows.len(),"fitted_windows":fits.len(),
        "suggested_offset_seconds":if *stable&&*scale==1.0{Some((offset*1000.0).round()/1000.0)}else{None},
        "windows":fits.iter().map(|(w,f)|json!({"start":w.start,"end":w.end,"offset_seconds":f.offset,"score":f.score,"alternative_margin":f.margin,"matched_onsets":f.matched,"reference_cues":f.reference_count})).collect::<Vec<_>>(),
        "timing_verified":false})
}

#[cfg(test)]
mod tests {
    use super::*;
    fn reference() -> SubtitleReferenceSamples {
        let windows = vec![
            Window {
                start: 100.0,
                end: 130.0,
            },
            Window {
                start: 600.0,
                end: 630.0,
            },
            Window {
                start: 1100.0,
                end: 1130.0,
            },
        ];
        let cues = windows
            .iter()
            .enumerate()
            .flat_map(|(w, window)| {
                (0..12).map(move |i| {
                    let start = window.start
                        + 1.0
                        + i as f64 * 2.2
                        + ((i * 17 + w * 13) % 11) as f64 * 0.07;
                    Cue {
                        start,
                        end: start + 0.8 + (i % 3) as f64 * 0.18,
                    }
                })
            })
            .collect();
        SubtitleReferenceSamples {
            evidence_source: "test_fixture",
            stream_index: 2,
            codec: "ass".into(),
            language: Some("eng".into()),
            title: None,
            duration_seconds: 1200.0,
            windows,
            cues,
        }
    }
    fn check(reference: &SubtitleReferenceSamples, cues: &[Cue]) -> Value {
        compare(
            reference,
            cues,
            60.0,
            &CancellationToken::new(),
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
        )
    }
    #[test]
    fn distinguishes_compatible_constant_offset_and_common_frame_rate_drift() {
        let reference = reference();
        for (scale, offset, verdict) in [
            (1.0, 0.0, "compatible_samples"),
            (1.0, 7.3, "constant_offset"),
            (25.0 / 23.976, 7.0, "drift_detected"),
        ] {
            let cues = reference
                .cues
                .iter()
                .map(|c| Cue {
                    start: c.start * scale + offset,
                    end: c.end * scale + offset,
                })
                .collect::<Vec<_>>();
            let result = check(&reference, &cues);
            assert_eq!(result["verdict"], verdict, "{result}");
            assert_eq!(result["requires_full_reference"], scale != 1.0, "{result}");
            if scale == 1.0 {
                assert!(
                    (result["suggested_offset_seconds"].as_f64().unwrap() + offset).abs() < 0.15
                );
            }
        }
    }
    #[test]
    fn sparse_periodic_and_unrelated_subtitles_never_claim_compatibility() {
        let mut reference = reference();
        assert_eq!(
            check(
                &reference,
                &[Cue {
                    start: 1.0,
                    end: 2.0
                }]
            )["verdict"],
            "uncertain"
        );
        let unrelated = (0..500)
            .map(|i| Cue {
                start: i as f64 * 2.7,
                end: i as f64 * 2.7 + 0.4,
            })
            .collect::<Vec<_>>();
        assert_eq!(check(&reference, &unrelated)["verdict"], "uncertain");
        reference.cues = reference
            .windows
            .iter()
            .flat_map(|w| {
                (0..12).map(move |i| Cue {
                    start: w.start + i as f64 * 2.0,
                    end: w.start + i as f64 * 2.0 + 1.0,
                })
            })
            .collect();
        let periodic = (0..700)
            .map(|i| Cue {
                start: i as f64 * 2.0,
                end: i as f64 * 2.0 + 1.0,
            })
            .collect::<Vec<_>>();
        assert_eq!(check(&reference, &periodic)["verdict"], "uncertain");
    }
    #[test]
    fn a_cut_in_one_window_prevents_a_global_shift() {
        let reference = reference();
        let cues = reference
            .cues
            .iter()
            .map(|c| Cue {
                start: c.start + if c.start > 900.0 { 18.0 } else { 7.0 },
                end: c.end + if c.start > 900.0 { 18.0 } else { 7.0 },
            })
            .collect::<Vec<_>>();
        let result = check(&reference, &cues);
        assert!(
            matches!(
                result["verdict"].as_str(),
                Some("inconsistent_samples" | "uncertain")
            ),
            "{result}"
        );
        assert!(result["suggested_offset_seconds"].is_null());
        assert_eq!(result["requires_full_reference"], true);
    }

    #[test]
    fn sparse_late_window_must_not_hide_a_changed_offset() {
        let mut reference = reference();
        let mut late_count = 0;
        reference.cues.retain(|cue| {
            if cue.start < 1100.0 {
                return true;
            }
            late_count += 1;
            late_count <= 4
        });
        for (late_offset, expected) in [(7.3, "constant_offset"), (16.3, "inconsistent_samples")] {
            let cues = reference
                .cues
                .iter()
                .map(|c| {
                    let offset = if c.start >= 1100.0 { late_offset } else { 7.3 };
                    Cue {
                        start: c.start + offset,
                        end: c.end + offset,
                    }
                })
                .collect::<Vec<_>>();
            let result = check(&reference, &cues);
            assert_eq!(result["verdict"], expected, "{result}");
            assert_eq!(result["fitted_windows"], 3);
            assert_eq!(result["requires_full_reference"], late_offset != 7.3);
            if late_offset != 7.3 {
                assert!(result["suggested_offset_seconds"].is_null());
                assert_eq!(result["recommended_action"], "extract_reference_then_sync");
            }
        }
    }

    #[test]
    fn missing_late_window_requires_a_full_reference() {
        let mut reference = reference();
        reference.cues.retain(|c| c.start < 1100.0);
        let result = check(&reference, &reference.cues);
        assert_eq!(result["verdict"], "uncertain", "{result}");
        assert_eq!(result["reason"], "incomplete_sample_coverage");
        assert_eq!(result["requires_full_reference"], true);
        assert!(result["suggested_offset_seconds"].is_null());
    }
}
