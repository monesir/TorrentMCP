//! Read subtitle timestamps from a bounded Matroska Cues index, without media payloads.
//!
//! Layout and timestamps: https://www.matroska.org/technical/cues.html
//! Unindexed formats retain the existing bounded packet reader. This is deliberately
//! an index reader, not a general-purpose demuxer or a subtitle text extractor.
use super::{Cue, SampleOutcome, SubtitleComparisonRequest, SubtitleReferenceSamples, sample_windows};
use crate::{SearchError, media::gateway::ReadGateway};
use std::collections::HashSet;

use crate::media::matroska::ebml::*;

#[derive(Debug, Clone)]
pub(super) struct Track {
    pub(super) index: u64,
    pub(super) number: u64,
    pub(super) codec: &'static str,
    codec_id: String,
    text_supported: bool,
    language: Option<String>,
    language_basis: &'static str,
    title: Option<String>,
    dispositions: Vec<&'static str>,
    pub(super) timing_supported: bool,
}

fn subtitle_tracks(bytes: &[u8]) -> Result<Vec<Track>, SearchError> {
    let mut numbers = HashSet::new();
    let mut stream_index = 0;
    let mut subtitles = Vec::new();
    for entry in children(bytes)?
        .into_iter()
        .filter(|entry| entry.id == 0xae)
    {
        let fields = children(entry.data)?;
        let kind = field(&fields, 0x83)?
            .map(unsigned)
            .transpose()?
            .unwrap_or(0);
        let codec_id = field(&fields, 0x86)?
            .map(text)
            .transpose()?
            .unwrap_or_default();
        // FFmpeg creates streams in TrackEntry order, skipping unsupported types
        // or inconsistent CodecID prefixes. TrackNumber is NOT a stream index.
        let accepted = match kind {
            1 => codec_id.starts_with('V'),
            2 => codec_id.starts_with('A'),
            17 | 33 => codec_id.starts_with(['S', 'D']),
            _ => false,
        };
        if !accepted {
            continue;
        }
        let number = field(&fields, 0xd7)?
            .map(unsigned)
            .transpose()?
            .filter(|n| *n > 0)
            .ok_or_else(invalid)?;
        if !numbers.insert(number) {
            return Err(invalid());
        }
        if kind == 17 || kind == 33 {
            let codec = match (kind, codec_id.as_str()) {
                (17, "S_TEXT/ASS" | "S_ASS") => "ass",
                (17, "S_TEXT/SSA" | "S_SSA") => "ssa",
                (17, "S_TEXT/UTF8") => "subrip",
                (17, "S_TEXT/WEBVTT") => "webvtt",
                (17, "S_HDMV/PGS") => "hdmv_pgs_subtitle",
                (17, "S_VOBSUB") => "dvd_subtitle",
                _ => "unknown",
            };
            let text_supported = matches!(codec, "ass" | "ssa" | "subrip" | "webvtt");
            let scale = field(&fields, 0x23314f)?
                .map(float)
                .transpose()?
                .unwrap_or(1.0);
            let delay = field(&fields, 0x56aa)?
                .map(unsigned)
                .transpose()?
                .unwrap_or(0);
            let offset = field(&fields, 0x537f)?.is_some_and(|data| data.iter().any(|b| *b != 0));
            let language_tag = field(&fields, 0x22b59d)?.or(field(&fields, 0x22b59c)?);
            let language = language_tag.map(text).transpose()?.or(Some("eng".into()));
            let mut dispositions = Vec::new();
            for (id, name, default) in [
                (0x88, "default", 1),
                (0x55aa, "forced", 0),
                (0x55ab, "hearing_impaired", 0),
                (0x55ae, "original", 0),
                (0x55af, "comment", 0),
            ] {
                if field(&fields, id)?
                    .map(unsigned)
                    .transpose()?
                    .unwrap_or(default)
                    != 0
                {
                    dispositions.push(name);
                }
            }
            subtitles.push(Track {
                index: stream_index,
                number,
                codec,
                codec_id,
                text_supported,
                language,
                language_basis: if language_tag.is_some() {
                    "container_tag"
                } else {
                    "matroska_default"
                },
                title: field(&fields, 0x536e)?.map(text).transpose()?,
                dispositions,
                timing_supported: scale == 1.0 && delay == 0 && !offset,
            });
        }
        stream_index += 1;
    }
    Ok(subtitles)
}

pub(super) fn selected_track(bytes: &[u8], index: u64) -> Result<Option<Track>, SearchError> {
    Ok(subtitle_tracks(bytes)?
        .into_iter()
        .find(|track| track.index == index && track.text_supported))
}

pub(super) enum TaggedTrack {
    Unique(Track),
    NeedsSelection(serde_json::Value),
}

pub(super) fn tagged_track(bytes: &[u8], language: &str) -> Result<TaggedTrack, SearchError> {
    let tracks = subtitle_tracks(bytes)?;
    let tagged: Vec<_> = tracks.iter().filter(|track| {
        track.language_basis == "container_tag"
            && track.language.as_deref().and_then(crate::media::normalize_language).as_deref()
                == Some(language)
    }).collect();
    if let [track] = tagged.as_slice()
        && track.timing_supported
        && matches!(track.codec, "ass" | "ssa" | "subrip")
        && !track.dispositions.iter().any(|flag| matches!(*flag, "forced" | "comment"))
        && !track.title.as_deref().is_some_and(|title| title
            .split(|ch: char| !ch.is_alphanumeric())
            .any(|word| matches!(word.to_ascii_lowercase().as_str(), "forced" | "signs" | "songs" | "karaoke" | "commentary")))
    {
        return Ok(TaggedTrack::Unique((*track).clone()));
    }
    Ok(TaggedTrack::NeedsSelection(serde_json::json!({
        "state":"needs_selection",
        "reason":if tagged.is_empty() {"tagged_language_not_found"} else {"choose_an_explicit_subtitle_track"},
        "tracks":tracks.iter().map(track_descriptor).collect::<Vec<_>>(),
        "requested_language":language,"evidence_source":"matroska_track_headers"
    })))
}

fn track_descriptor(track: &Track) -> serde_json::Value {
    serde_json::json!({
        "index":track.index,"track_number":track.number,"kind":"subtitle","codec":track.codec,"codec_id":track.codec_id,
        "language":track.language.as_deref().and_then(crate::media::normalize_language),"language_basis":track.language_basis,
        "language_tag":track.language.as_deref().filter(|_| track.language_basis == "container_tag"),
        "title":track.title,"dispositions":track.dispositions,"sample_comparison_supported":track.text_supported && track.timing_supported,
    })
}

pub(super) async fn catalog(
    gateway: &ReadGateway,
) -> Result<Option<serde_json::Value>, SearchError> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| invalid())?;
    let mut reader = Reader {
        gateway,
        client,
        cached: (0, Vec::new()),
        limit: gateway.size,
    };
    let Some(document) = reader.document_for(&[TRACKS]).await? else {
        return Ok(None);
    };
    let Some(position) = document.positions.get(&TRACKS) else {
        return Err(invalid());
    };
    let tracks = subtitle_tracks(&reader.element(*position, TRACKS).await?)?;
    Ok(Some(
        serde_json::json!({"tracks":tracks.iter().map(track_descriptor).collect::<Vec<_>>(),
            "evidence_source":"matroska_track_headers","scope":"subtitle_track_metadata_only"}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::MediaInput;
    use std::io::{Seek, SeekFrom, Write};

    fn element(id: u64, payload: &[u8]) -> Vec<u8> {
        let id_bytes = id.to_be_bytes();
        let start = id_bytes.iter().position(|byte| *byte != 0).unwrap();
        let mut result = id_bytes[start..].to_vec();
        result.extend_from_slice(&((1u64 << 56) | payload.len() as u64).to_be_bytes());
        result.extend_from_slice(payload);
        result
    }
    fn number(id: u64, n: u64) -> Vec<u8> {
        element(id, &n.to_be_bytes())
    }
    fn track(number_value: u64, kind: u64, codec: &str) -> Vec<u8> {
        track_with_language(number_value, kind, codec, None)
    }
    fn track_with_language(number_value: u64, kind: u64, codec: &str, language: Option<&str>) -> Vec<u8> {
        let mut fields = [
            number(0xd7, number_value),
            number(0x83, kind),
            element(0x86, codec.as_bytes()),
        ].concat();
        if let Some(language) = language {
            fields.extend(element(0x22b59c, language.as_bytes()));
        }
        element(
            0xae,
            &fields,
        )
    }
    fn point(time: u64, duration: Option<u64>, number_value: u64) -> Vec<u8> {
        let mut fields = [number(0xf7, number_value), number(0xf1, 4096)].concat();
        if let Some(duration) = duration {
            fields.extend(number(0xb2, duration));
        }
        element(0xbb, &[number(0xb3, time), element(0xb7, &fields)].concat())
    }
    #[test]
    fn stream_index_is_not_track_number_and_duplicate_tracks_are_rejected() {
        let tracks = [
            track(70, 99, "ignored"),
            track(9, 1, "V_MPEG4/ISO/AVC"),
            track(15, 2, "A_AAC"),
            track(27, 17, "S_TEXT/ASS"),
        ]
        .concat();
        assert_eq!(selected_track(&tracks, 2).unwrap().unwrap().number, 27);
        assert!(selected_track(&tracks, 0).unwrap().is_none());
        assert!(selected_track(&[tracks, track(27, 17, "S_TEXT/UTF8")].concat(), 2).is_err());
    }
    #[test]
    fn ambiguous_tag_returns_the_choices_without_picking_an_index() {
        let tracks = [
            track_with_language(27, 17, "S_TEXT/ASS", Some("eng")),
            track_with_language(28, 17, "S_TEXT/UTF8", Some("eng")),
        ].concat();
        let TaggedTrack::NeedsSelection(value) = tagged_track(&tracks, "en").unwrap() else {
            panic!("two English tracks cannot resolve to one index");
        };
        assert_eq!(value["state"], "needs_selection");
        assert_eq!(value["tracks"].as_array().unwrap().len(), 2);
    }
    #[tokio::test]
    async fn unindexed_tagged_reference_preserves_the_exact_packet_probe_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unindexed.mkv");
        let tracks = element(TRACKS, &[
            track(9, 1, "V_MPEG4/ISO/AVC"),
            track_with_language(27, 17, "S_TEXT/ASS", Some("eng")),
        ].concat());
        let signature = element(0x1a45dfa3, &element(0x4282, b"matroska"));
        std::fs::write(&path, [signature, element(SEGMENT, &tracks)].concat()).unwrap();
        let request: SubtitleComparisonRequest = serde_json::from_value(serde_json::json!({
            "source":{"kind":"media","input":{"kind":"local_file","path":path}},
            "tagged_language":"en","candidates":[{"id":"candidate","path":"candidate.srt"}]
        })).unwrap();
        let gateway = ReadGateway::start(&MediaInput::LocalFile { path }, 65536).await.unwrap();
        assert!(matches!(sample(&request, &gateway).await.unwrap(), Some(Sample::ProbeIndex(1))));
        gateway.stop().await;
    }
    #[test]
    fn malformed_headers_and_missing_or_overflowing_durations_never_invent_timing() {
        for bytes in [&[0][..], &[0xff][..], &[0x81, 0x7f][..]] {
            assert!(header(bytes, 0, 8).is_err());
        }
        let segment = Location {
            id: SEGMENT,
            body: 100,
            end: 1_000_000,
            unknown_size: false,
        };
        assert!(
            indexed_cues(&point(1000, None, 27), 27, 0.001, segment)
                .unwrap()
                .is_none()
        );
        assert!(indexed_cues(&point(u64::MAX, Some(2), 27), 27, 0.001, segment).is_err());
        let cues = indexed_cues(&point(1000, Some(900), 27), 27, 0.001, segment)
            .unwrap()
            .unwrap();
        assert_eq!(cues[0].start, 1.0);
        assert!((cues[0].end - 1.9).abs() < 1e-12);
    }
    #[tokio::test]
    async fn sparse_large_media_payload_is_skipped_and_only_index_bytes_are_charged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("indexed.mkv");
        let ebml = element(0x1a45dfa3, &element(0x4282, b"matroska"));
        let info = element(
            INFO,
            &[
                number(0x2ad7b1, 1_000_000),
                element(0x4489, &1200000f64.to_be_bytes()),
            ]
            .concat(),
        );
        let tracks = element(
            TRACKS,
            &[
                track(9, 1, "V_MPEG4/ISO/AVC"),
                track(15, 2, "A_AAC"),
                track_with_language(27, 17, "S_TEXT/ASS", Some("eng")),
            ]
            .concat(),
        );
        let cue_offset = 64 * 1024 * 1024u64;
        let seek = element(
            SEEK_HEAD,
            &element(
                0x4dbb,
                &[
                    element(0x53ab, &CUES.to_be_bytes()[4..]),
                    number(0x53ac, cue_offset),
                ]
                .concat(),
            ),
        );
        let mut cue_points = Vec::new();
        for start in [144_000, 576_000, 1_008_000] {
            for index in 0..10 {
                cue_points.extend(point(start + index * 2500, Some(1400), 27));
            }
        }
        let cues = element(CUES, &cue_points);
        let prefix = [seek, info, tracks].concat();
        let cluster = element(CLUSTER, &[]);
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&ebml).unwrap();
        file.write_all(&SEGMENT.to_be_bytes()[4..]).unwrap();
        file.write_all(&[1, 255, 255, 255, 255, 255, 255, 255])
            .unwrap();
        let segment_base = file.stream_position().unwrap();
        file.write_all(&prefix).unwrap();
        file.write_all(&cluster).unwrap();
        file.seek(SeekFrom::Start(segment_base + cue_offset))
            .unwrap();
        file.write_all(&cues).unwrap();
        drop(file);
        let gateway = ReadGateway::start(&MediaInput::LocalFile { path: path.clone() }, 65536)
            .await
            .unwrap();
        let request:SubtitleComparisonRequest=serde_json::from_value(serde_json::json!({"source":{"kind":"media","input":{"kind":"local_file","path":"unused"}},"stream_index":2,"candidates":[{"id":"unused","path":"unused.srt"}]})).unwrap();
        let Sample::Outcome(SampleOutcome::Samples(sampled)) = sample(&request, &gateway).await.unwrap().unwrap() else {
            panic!("explicit selection should return reference samples");
        };
        assert_eq!(sampled.cues.len(), 30);
        assert_eq!(sampled.evidence_source, "matroska_subtitle_cue_index");
        assert!(
            gateway
                .state
                .bytes_read
                .load(std::sync::atomic::Ordering::Relaxed)
                < 16384
        );
        gateway.stop().await;

        let mut tagged = request.clone();
        tagged.stream_index = None;
        tagged.tagged_language = Some("en".into());
        tagged.validate().unwrap();
        let mut observations = Vec::new();
        for explicit in [true, false, false, true] {
            let start = std::time::Instant::now();
            let mut reads = 0;
            if explicit {
                let discovery = ReadGateway::start(&MediaInput::LocalFile { path: path.clone() }, 65536).await.unwrap();
                let tracks = catalog(&discovery).await.unwrap().unwrap();
                assert_eq!(tracks["tracks"][0]["index"], 2);
                reads += discovery.state.requests.load(std::sync::atomic::Ordering::Relaxed);
                discovery.stop().await;
            }
            let gateway = ReadGateway::start(&MediaInput::LocalFile { path: path.clone() }, 65536).await.unwrap();
            let selected = if explicit { &request } else { &tagged };
            let Sample::Outcome(SampleOutcome::Samples(result)) = sample(selected, &gateway).await.unwrap().unwrap() else {
                panic!("both selectors should return reference samples");
            };
            assert_eq!(result.stream_index, sampled.stream_index);
            assert_eq!(result.cues.len(), sampled.cues.len());
            for (actual, expected) in result.cues.iter().zip(&sampled.cues) {
                assert_eq!((actual.start, actual.end), (expected.start, expected.end));
            }
            reads += gateway.state.requests.load(std::sync::atomic::Ordering::Relaxed);
            gateway.stop().await;
            observations.push((explicit, reads, start.elapsed().as_micros()));
        }
        assert!(observations[1].1 < observations[0].1);
        println!("tagged_comparison_reads_and_micros={observations:?}");

        // A larger but structurally valid subtitle index must fail within the
        // chosen budget, rather than accepting incomplete timing or raising it.
        let mut dense_points = Vec::new();
        for index in 0..2000 {
            dense_points.extend(point(1000 + index * 500, Some(400), 27));
        }
        let dense_cues = element(CUES, &dense_points);
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(segment_base + cue_offset))
            .unwrap();
        file.write_all(&dense_cues).unwrap();
        drop(file);
        let gateway = ReadGateway::start(&MediaInput::LocalFile { path }, 65536)
            .await
            .unwrap();
        let error = sample(&request, &gateway)
            .await
            .err()
            .expect("A large index must not fit 64 KiB");
        assert!(error.to_string().contains("read_budget_exceeded"));
        assert!(
            gateway
                .state
                .bytes_read
                .load(std::sync::atomic::Ordering::Relaxed)
                <= 65536
        );
        gateway.stop().await;
    }
}

fn indexed_cues(
    bytes: &[u8],
    track: u64,
    scale: f64,
    segment: Location,
) -> Result<Option<Vec<Cue>>, SearchError> {
    let mut cues = Vec::new();
    for point in children(bytes)?
        .into_iter()
        .filter(|entry| entry.id == 0xbb)
    {
        let fields = children(point.data)?;
        let time = field(&fields, 0xb3)?
            .map(unsigned)
            .transpose()?
            .ok_or_else(invalid)?;
        for position in fields.iter().filter(|entry| entry.id == 0xb7) {
            let positions = children(position.data)?;
            let number = field(&positions, 0xf7)?
                .map(unsigned)
                .transpose()?
                .ok_or_else(invalid)?;
            if number != track {
                continue;
            }
            let cluster = field(&positions, 0xf1)?
                .map(unsigned)
                .transpose()?
                .ok_or_else(invalid)?;
            if cluster >= segment.end - segment.body {
                return Err(invalid());
            }
            let Some(duration) = field(&positions, 0xb2)?
                .map(unsigned)
                .transpose()?
                .filter(|n| *n > 0)
            else {
                return Ok(None); // No guessing duration from the following cue.
            };
            let start = time as f64 * scale;
            let end = time.checked_add(duration).ok_or_else(invalid)? as f64 * scale;
            if !end.is_finite()
                || start < 0.0
                || end > 86400.0
                || end <= start
                || cues.len() >= 10000
            {
                return Err(invalid());
            }
            cues.push(Cue { start, end });
        }
    }
    if cues.is_empty() {
        return Ok(None);
    }
    cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    cues.dedup_by(|a, b| a.start == b.start && a.end == b.end);
    Ok(Some(cues))
}

pub(super) enum Sample {
    Outcome(SampleOutcome),
    ProbeIndex(u64),
}

pub(super) async fn sample(
    request: &SubtitleComparisonRequest,
    gateway: &ReadGateway,
) -> Result<Option<Sample>, SearchError> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| invalid())?;
    let mut reader = Reader {
        gateway,
        client,
        cached: (0, Vec::new()),
        limit: gateway.size,
    };
    let Some(document) = reader.document().await? else {
        return Ok(None);
    };
    let segment = document.segment;
    let positions = document.positions;
    if request.stream_index.is_some() && (!positions.contains_key(&INFO) || !positions.contains_key(&CUES)) {
        return Ok(None);
    }
    let Some(tracks) = positions.get(&TRACKS) else {
        return Ok(None);
    };
    let tracks = reader.element(*tracks, TRACKS).await?;
    let track = match request.stream_index {
        Some(index) => match selected_track(&tracks, index)? {
            Some(track) => track,
            None => return Ok(None),
        },
        None => match tagged_track(&tracks, request.tagged_language.as_deref().expect("validated selector"))? {
            TaggedTrack::Unique(track) => track,
            TaggedTrack::NeedsSelection(value) => return Ok(Some(Sample::Outcome(SampleOutcome::NeedsSelection(value)))),
        },
    };
    let fallback = || Ok(Some(Sample::ProbeIndex(track.index)));
    let (Some(info), Some(cues)) = (positions.get(&INFO), positions.get(&CUES)) else {
        return fallback();
    };
    let info = reader.element(*info, INFO).await?;
    let fields = children(&info)?;
    let scale = field(&fields, 0x2ad7b1)?
        .map(unsigned)
        .transpose()?
        .unwrap_or(1_000_000) as f64
        / 1_000_000_000.0;
    if scale <= 0.0 {
        return Err(invalid());
    }
    let Some(duration) = field(&fields, 0x4489)?.map(float).transpose()? else {
        return fallback();
    };
    let duration = duration * scale;
    if !(30.0..=86400.0).contains(&duration) {
        return fallback();
    }
    if !track.timing_supported {
        return fallback();
    }
    let cue_data = reader.element(*cues, CUES).await?;
    let Some(mut cues) = indexed_cues(&cue_data, track.number, scale, segment)? else {
        return fallback();
    };
    let windows = sample_windows(request, duration);
    cues.retain(|cue| {
        windows
            .iter()
            .any(|window| cue.start >= window.start && cue.start < window.end)
    });
    if cues.is_empty() {
        return Err(SearchError::Runtime("reference_no_cues".into()));
    }
    Ok(Some(Sample::Outcome(SampleOutcome::Samples(SubtitleReferenceSamples {
        stream_index: track.index,
        codec: track.codec.into(),
        language: track.language,
        title: track.title,
        duration_seconds: duration,
        windows,
        cues,
        evidence_source: "matroska_subtitle_cue_index",
    }))))
}
