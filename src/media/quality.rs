use super::{MediaInspectionReport, MediaStream};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::LazyLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleFormat {
    Text,
    Image,
    Unknown,
}

impl SubtitleFormat {
    pub(super) fn from_codec(codec: Option<&str>) -> Self {
        match codec {
            Some("hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle" | "xsub") => Self::Image,
            Some(
                "ass" | "ssa" | "subrip" | "srt" | "webvtt" | "mov_text" | "text" | "microdvd"
                | "subviewer" | "subviewer1" | "sami" | "realtext" | "jacosub" | "mpl2" | "vplayer"
                | "pjs" | "stl" | "scc" | "ttml" | "eia_608",
            ) => Self::Text,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum QualityAnomalyFlag {
    PossibleVfr {
        stream_index: u64,
        average_frame_rate: String,
        base_frame_rate: String,
    },
    VideoBitrateExceedsContainer {
        stream_index: u64,
        video_bitrate_bps: u64,
        video_bitrate_basis: String,
        video_duration_seconds: f64,
        container_duration_seconds: f64,
        overall_bitrate_bps: u64,
        overall_bitrate_basis: String,
    },
    UnusuallyLowVideoBitrate {
        stream_index: u64,
        video_bitrate_bps: u64,
        video_bitrate_basis: String,
        bits_per_pixel_per_frame: f64,
    },
    PossibleUpscale {
        stream_index: u64,
        source_width_tag: u64,
        source_height_tag: u64,
        encoded_width: u64,
        encoded_height: u64,
    },
    UpscaleDeclaredInFilename,
    FilenameAudioChannelsMismatch {
        claimed_channels: u64,
        observed_channels: Vec<u64>,
    },
    FilenameAudioLanguageMismatch {
        claimed_language: String,
        tagged_languages: Vec<String>,
    },
    FilenameSubtitleLanguageMismatch {
        claimed_language: String,
        tagged_languages: Vec<String>,
    },
}

static UPSCALE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^\p{L}\p{N}])(?:upscaled?|upscl)(?:$|[^\p{L}\p{N}])").unwrap()
});

fn fps(rational: &str) -> Option<f64> {
    let (numerator, denominator) = rational.split_once('/')?;
    let value = numerator.parse::<u32>().ok()? as f64 / denominator.parse::<u32>().ok()? as f64;
    (value.is_finite() && value > 0.0).then_some(value)
}

fn check_framerate(stream: &MediaStream) -> Option<QualityAnomalyFlag> {
    let average = stream.frame_rate.as_ref()?;
    let base = stream.base_frame_rate.as_ref()?;
    let (average_fps, base_fps) = (fps(average)?, fps(base)?);
    // For instance, 24000/1001 versus 24 alone is ordinary NTSC rounding.
    // A meaningful difference is still only a hint from headers.
    ((average_fps - base_fps).abs() > 0.02 * average_fps).then(|| QualityAnomalyFlag::PossibleVfr {
        stream_index: stream.index,
        average_frame_rate: average.clone(),
        base_frame_rate: base.clone(),
    })
}

fn check_upscale(stream: &MediaStream) -> Option<QualityAnomalyFlag> {
    let dimension = |name: &str| {
        stream
            .tags
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))?
            .1
            .parse::<u64>()
            .ok()
    };
    let (source_width, source_height) = (dimension("SOURCE_WIDTH")?, dimension("SOURCE_HEIGHT")?);
    let (width, height) = (stream.width?, stream.height?);
    (source_width > 0
        && source_height > 0
        && width as f64 >= 1.2 * source_width as f64
        && height as f64 >= 1.2 * source_height as f64)
        .then_some(QualityAnomalyFlag::PossibleUpscale {
            stream_index: stream.index,
            source_width_tag: source_width,
            source_height_tag: source_height,
            encoded_width: width,
            encoded_height: height,
        })
}

fn bits_per_pixel_per_frame(stream: &MediaStream, bitrate: u64) -> Option<f64> {
    if !matches!(
        stream.codec.as_deref(),
        Some("h264" | "hevc" | "av1" | "vp9")
    ) {
        return None;
    }
    let pixels = stream.width? as f64 * stream.height? as f64;
    let frames = fps(stream.frame_rate.as_deref()?)?;
    ((16.0..=120.0).contains(&frames) && pixels >= 1280.0 * 650.0)
        .then_some(bitrate as f64 / (pixels * frames))
}

fn channels(layout: &str) -> Option<u64> {
    let mut parts = layout.split('.');
    let base = parts.next()?.parse::<u64>().ok()?;
    let lfe = parts.next()?.parse::<u64>().ok()?;
    let height = parts.next().map_or(Some(0), |part| part.parse().ok())?;
    if parts.next().is_some() {
        return None;
    }
    base.checked_add(lfe)?.checked_add(height)
}

fn language_mismatches(
    streams: &[MediaStream],
    kind: &str,
    claimed: Vec<&str>,
) -> Vec<(String, Vec<String>)> {
    let observed = streams
        .iter()
        .filter(|stream| stream.kind == kind)
        .map(|stream| stream.language.as_deref())
        .map(|lang| lang.filter(|code| !matches!(*code, "mul" | "zxx" | "mis")))
        .collect::<Option<BTreeSet<_>>>();
    let Some(observed) = observed else {
        return vec![];
    };
    // No same-kind tag can be checked when the file has no tracks of this kind.
    if observed.is_empty() {
        return vec![];
    }
    claimed
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|language| !observed.contains(language))
        .map(|language| {
            (
                language.to_owned(),
                observed.iter().map(|&lang| lang.to_owned()).collect(),
            )
        })
        .collect()
}

impl MediaInspectionReport {
    pub(super) fn check_headers(&mut self) {
        for stream in self.streams.iter().filter(|stream| {
            stream.kind == "video" && stream.dispositions.get("attached_pic") != Some(&true)
        }) {
            self.quality_anomaly_flags.extend(check_framerate(stream));
            self.quality_anomaly_flags.extend(check_upscale(stream));
            let Some(video) = stream.bitrate_bps.value else {
                continue;
            };
            let overall = &self.format.overall_bitrate_bps;
            // Compare estimated bytes over each duration. A shorter video
            // track can legitimately have a higher average than the container.
            if let (Some(total), Some(video_duration), Some(container_duration)) = (
                overall.value,
                stream.duration_seconds,
                self.format.duration_seconds,
            ) && video as f64 * video_duration > total as f64 * container_duration * 1.15
                && container_duration > 0.0
            {
                self.quality_anomaly_flags
                    .push(QualityAnomalyFlag::VideoBitrateExceedsContainer {
                        stream_index: stream.index,
                        video_bitrate_bps: video,
                        video_bitrate_basis: stream.bitrate_bps.basis.clone(),
                        video_duration_seconds: video_duration,
                        container_duration_seconds: container_duration,
                        overall_bitrate_bps: total,
                        overall_bitrate_basis: overall.basis.clone(),
                    });
            } else if let Some(value) = bits_per_pixel_per_frame(stream, video)
                && value < 0.02
            {
                self.quality_anomaly_flags
                    .push(QualityAnomalyFlag::UnusuallyLowVideoBitrate {
                        stream_index: stream.index,
                        video_bitrate_bps: video,
                        video_bitrate_basis: stream.bitrate_bps.basis.clone(),
                        bits_per_pixel_per_frame: (value * 10000.0).round() / 10000.0,
                    });
            }
        }
    }

    pub(crate) fn check_filename(&mut self, filename: &str) {
        let (quality, audio_languages, subtitle_languages) =
            crate::analysis::inspection_name_claims(filename);
        let mut checks = Vec::new();
        if UPSCALE.is_match(filename) {
            checks.push(QualityAnomalyFlag::UpscaleDeclaredInFilename);
        }
        if let Some(claimed) = quality.audio_channels.as_deref().and_then(channels)
            && let Some(observed) = self
                .streams
                .iter()
                .filter(|stream| stream.kind == "audio")
                .map(|stream| stream.channels)
                .collect::<Option<BTreeSet<_>>>()
            && !observed.is_empty()
            && !observed.contains(&claimed)
        {
            checks.push(QualityAnomalyFlag::FilenameAudioChannelsMismatch {
                claimed_channels: claimed,
                observed_channels: observed.into_iter().collect(),
            });
        }
        for (claimed_language, tagged_languages) in
            language_mismatches(&self.streams, "audio", audio_languages)
        {
            checks.push(QualityAnomalyFlag::FilenameAudioLanguageMismatch {
                claimed_language,
                tagged_languages,
            });
        }
        for (claimed_language, tagged_languages) in
            language_mismatches(&self.streams, "subtitle", subtitle_languages)
        {
            checks.push(QualityAnomalyFlag::FilenameSubtitleLanguageMismatch {
                claimed_language,
                tagged_languages,
            });
        }
        for flag in checks {
            if !self.quality_anomaly_flags.contains(&flag) {
                self.quality_anomaly_flags.push(flag);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_height_speaker_layouts_to_channel_totals() {
        assert_eq!(channels("7.1.4"), Some(12));
        assert_eq!(channels("5.1.2"), Some(8));
        assert_eq!(channels("5.1"), Some(6));
        assert_eq!(channels("5.1.2.4"), None);
        let raw = json!({"streams":[{"index":0,"codec_type":"audio","channels":6}]});
        let mut report = build_report(raw, &StreamSelection::default(), 10, "local_file").unwrap();
        report.check_filename("Film.1080p.TrueHD.7.1.4.Atmos.mkv");
        assert!(report.quality_anomaly_flags.iter().any(|flag| matches!(flag,
            QualityAnomalyFlag::FilenameAudioChannelsMismatch { claimed_channels:12, .. })));
    }
    use crate::media::{StreamSelection, report::build_report};
    use serde_json::json;

    #[test]
    fn reports_mismatches_and_keeps_header_evidence_and_subtitle_formats() {
        let raw = json!({"format":{"bit_rate":"3000000","duration":"100"},"streams":[
            {"index":0,"codec_type":"video","codec_name":"hevc","width":3840,"height":2160,
             "avg_frame_rate":"24000/1001","r_frame_rate":"60/1",
             "tags":{"BPS":"5000000","DURATION":"00:01:40.000000000","SOURCE_WIDTH":"1920","SOURCE_HEIGHT":"1080"}},
            {"index":1,"codec_type":"audio","channels":2,"tags":{"language":"jpn"}},
            {"index":4,"codec_type":"subtitle","codec_name":"hdmv_pgs_subtitle","tags":{"language":"eng"}},
            {"index":7,"codec_type":"subtitle","codec_name":"dvd_subtitle","tags":{"language":"eng"}},
            {"index":8,"codec_type":"subtitle","codec_name":"ass","tags":{"language":"eng"}}
        ]});
        let mut report = build_report(raw, &StreamSelection::default(), 10, "local_file").unwrap();
        report.check_headers();
        report.check_filename("Film.2160p.Upscaled.TrueHD.7.1.English.Audio.Arabic.Subs.mkv");
        let flags = serde_json::to_value(report.quality_anomaly_flags).unwrap();
        assert_eq!(flags[0]["code"], "possible_vfr");
        assert_eq!(flags[1]["code"], "possible_upscale");
        assert_eq!(flags[2]["code"], "video_bitrate_exceeds_container");
        assert_eq!(flags[2]["video_bitrate_basis"], "container_statistics_tag");
        assert_eq!(flags[3]["code"], "upscale_declared_in_filename");
        assert_eq!(flags[4]["claimed_channels"], 8);
        assert_eq!(flags[5]["claimed_language"], "en");
        assert_eq!(flags[6]["claimed_language"], "ar");
        assert_eq!(
            report.streams[2].subtitle_format,
            Some(SubtitleFormat::Image)
        );
        assert_eq!(
            report.streams[3].subtitle_format,
            Some(SubtitleFormat::Image)
        );
        assert_eq!(
            report.streams[4].subtitle_format,
            Some(SubtitleFormat::Text)
        );
    }

    #[test]
    fn avoids_flags_for_rounding_crops_covers_or_unknown_audio_tags() {
        let raw = json!({"format":{"bit_rate":"3000000","duration":"100"},"streams":[
            {"index":0,"codec_type":"video","codec_name":"hevc","width":1920,"height":800,
             "avg_frame_rate":"24000/1001","r_frame_rate":"24/1","bit_rate":"5000000","duration":"50"},
            {"index":1,"codec_type":"video","codec_name":"mjpeg","bit_rate":"9999999","disposition":{"attached_pic":1}},
            {"index":2,"codec_type":"audio","channels":6,"tags":{"language":"jpn"}},
            {"index":3,"codec_type":"audio"},
            {"index":4,"codec_type":"subtitle","codec_name":"unknown","tags":{"language":"ara"}}
        ]});
        let mut report = build_report(raw, &StreamSelection::default(), 10, "local_file").unwrap();
        report.check_headers();
        report.check_filename("Film.1080p.DDP5.1.English.Audio.Arabic.Subs.mkv");
        assert!(report.quality_anomaly_flags.is_empty());
        assert_eq!(
            report.streams[4].subtitle_format,
            Some(SubtitleFormat::Unknown)
        );
    }
}
