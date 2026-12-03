use serde_json::{Value, json};
use std::{
    io::{Seek, SeekFrom, Write},
    path::Path,
};
use tokio_util::sync::CancellationToken;
use torrent_search::{
    media::subtitles::{SubtitleExtractRequest, extract_subtitle},
    torrent::TorrentRuntime,
};

fn header(id: u64, size: u64) -> Vec<u8> {
    let id = id.to_be_bytes();
    let mut bytes = id[id.iter().position(|n| *n != 0).unwrap()..].to_vec();
    bytes.extend(((1u64 << 56) | size).to_be_bytes());
    bytes
}
fn element(id: u64, data: &[u8]) -> Vec<u8> {
    [header(id, data.len() as u64), data.to_vec()].concat()
}
fn number(id: u64, n: u64) -> Vec<u8> {
    element(id, &n.to_be_bytes())
}
const ASS: &str = "[Script Info]\nScriptType: v4.00+\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,24,&H00FFFFFF,&H00FFFFFF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";

// Sparse 64-MiB A/V payload separates the headers from real subtitle packets.
fn fixture(path: &Path, ass: bool, count: Option<u64>, missing: bool, wrong: bool) {
    fixture_with_tags(path, ass, count, missing, wrong, &[]);
}

fn fixture_with_tags(path: &Path, ass: bool, count: Option<u64>, missing: bool, wrong: bool, tags: &[&str]) {
    let track = |number_value, kind, codec: &str, extra: Vec<u8>| {
        element(
            0xae,
            &[
                number(0xd7, number_value),
                number(0x83, kind),
                element(0x86, codec.as_bytes()),
                extra,
            ]
            .concat(),
        )
    };
    let private = if ass {
        element(0x63a2, ASS.as_bytes())
    } else {
        vec![]
    };
    let language_tag = if tags.is_empty() { vec![] } else { element(0x22b59c, b"ara") };
    let title = tags.first().map_or_else(Vec::new, |title| element(0x536e, title.as_bytes()));
    let extra_track = if let Some(other) = tags.get(1) {
        track(29, 17, "S_TEXT/UTF8", [element(0x22b59c, b"ara"), element(0x536e, other.as_bytes())].concat())
    } else {
        vec![]
    };
    let tracks = element(
        0x1654ae6b,
        &[
            track(11, 1, "V_MPEG4/ISO/AVC", vec![]),
            track(
                27,
                17,
                if ass { "S_TEXT/ASS" } else { "S_TEXT/UTF8" },
                [number(0x73c5, 42), private, language_tag, title].concat(),
            ),
            extra_track,
        ]
        .concat(),
    );
    let info = element(0x1549a966, &number(0x2ad7b1, 1_000_000));
    let tags = count
        .map(|n| {
            element(
                0x1254c367,
                &element(
                    0x7373,
                    &[
                        element(0x63c0, &number(0x63c5, 42)),
                        element(
                            0x67c8,
                            &[
                                element(0x45a3, b"NUMBER_OF_FRAMES"),
                                element(0x4487, n.to_string().as_bytes()),
                            ]
                            .concat(),
                        ),
                    ]
                    .concat(),
                ),
            )
        })
        .unwrap_or_default();
    let group = |offset: i16, text: &str| {
        element(
            0xa0,
            &[
                element(
                    0xa1,
                    &[
                        vec![0x80 | 27],
                        offset.to_be_bytes().to_vec(),
                        vec![0],
                        text.as_bytes().to_vec(),
                    ]
                    .concat(),
                ),
                number(0x9b, 1500),
            ]
            .concat(),
        )
    };
    let groups = [
        group(
            500,
            if ass {
                "1,2,Default,Name,10,20,30,karaoke,{\\b1}مرحبا, بالعالم\\Nثان"
            } else {
                "مرحبا, بالعالم\nثان"
            },
        ),
        group(
            3000,
            if ass {
                "0,0,Default,,0,0,0,,Earlier read order"
            } else {
                "Second line"
            },
        ),
    ];
    let stamp = number(0xe7, 10_000);
    let video_size = 64 * 1024 * 1024u64;
    let video_header = header(0xa3, video_size);
    let relative = stamp.len() as u64 + video_header.len() as u64 + video_size;
    let cue = |time, relative, cluster| {
        element(
            0xbb,
            &[
                number(0xb3, time),
                element(
                    0xb7,
                    &[
                        number(0xf7, 27),
                        number(0xf1, cluster),
                        number(0xf0, relative),
                        number(0xb2, 1500),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        )
    };
    let cues = |cluster| {
        element(
            0x1c53bb6b,
            &if missing {
                vec![]
            } else {
                [
                    cue(
                        10500,
                        if wrong { stamp.len() as u64 } else { relative },
                        cluster,
                    ),
                    cue(13000, relative + groups[0].len() as u64, cluster),
                ]
                .concat()
            },
        )
    };
    let cluster_offset = (info.len() + tracks.len() + tags.len() + cues(0).len()) as u64;
    let prefix = [info, tracks, tags, cues(cluster_offset)].concat();
    let ebml = element(0x1a45dfa3, &element(0x4282, b"matroska"));
    let segment = header(
        0x18538067,
        (prefix.len()
            + stamp.len()
            + video_header.len()
            + groups.iter().map(Vec::len).sum::<usize>()) as u64
            + video_size
            + 12,
    );
    let mut file = std::fs::File::create(path).unwrap();
    file.write_all(&ebml).unwrap();
    file.write_all(&segment).unwrap();
    file.write_all(&prefix).unwrap();
    file.write_all(&header(
        0x1f43b675,
        relative + groups.iter().map(Vec::len).sum::<usize>() as u64,
    ))
    .unwrap();
    file.write_all(&stamp).unwrap();
    file.write_all(&video_header).unwrap();
    let here = file.stream_position().unwrap();
    file.seek(SeekFrom::Start(here + video_size)).unwrap();
    for group in groups {
        file.write_all(&group).unwrap();
    }
}

fn request(input: &Path, output: &Path) -> SubtitleExtractRequest {
    serde_json::from_value(json!({"source":{"kind":"media","input":{"kind":"local_file","path":input}},"stream_index":1,"output_path":output,"limits":{"timeout_seconds":4,"max_read_bytes":65536}})).unwrap()
}

async fn run(request: SubtitleExtractRequest) -> Value {
    extract_subtitle(
        request,
        &TorrentRuntime::bundled(),
        None,
        CancellationToken::new(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn extracts_chosen_text_and_ass_styles_without_reading_large_video_payload() {
    for ass in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("video.mkv");
        let output = dir
            .path()
            .join(if ass { "chosen.ass" } else { "chosen.srt" });
        fixture(&input, ass, Some(2), false, false);
        let result = run(request(&input, &output)).await;
        assert_eq!(result["state"], "completed", "{result}");
        assert_eq!(result["cues_written"], 2);
        assert_eq!(result["container_packet_count_matches"], true);
        assert_eq!(result["complete_track_verified"], false);
        assert!(
            result["read_bytes_charged"].as_u64().unwrap() < 32768,
            "{result}"
        );
        let text = std::fs::read_to_string(&output).unwrap();
        if ass {
            assert!(text.starts_with(ASS));
            assert!(text.contains("Dialogue: 2,0:00:10.50,0:00:12.00,Default,Name,10,20,30,karaoke,{\\b1}مرحبا, بالعالم\\Nثان"),"{text}");
            assert!(text.find("Earlier read order").unwrap() < text.find("مرحبا").unwrap());
        } else {
            assert!(text.contains("00:00:10,500 --> 00:00:12,000\nمرحبا, بالعالم\nثان"));
        }
    }
}

#[tokio::test]
async fn missing_incomplete_wrong_index_and_wrong_format_never_publish_a_partial_file() {
    for mode in ["missing", "incomplete", "wrong", "format", "stream"] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("video.mkv");
        let output = dir.path().join(if mode == "format" {
            "out.ass"
        } else {
            "out.srt"
        });
        fixture(
            &input,
            false,
            Some(if mode == "incomplete" { 3 } else { 2 }),
            mode == "missing",
            mode == "wrong",
        );
        let mut req = request(&input, &output);
        if mode == "stream" {
            req.stream_index = Some(0);
        }
        let result = run(req).await;
        assert_eq!(result["state"], "partial", "{mode}: {result}");
        assert!(!output.exists());
    }
}

#[tokio::test]
async fn tagged_language_extracts_only_a_unique_supported_track() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("arabic.mkv");
    fixture_with_tags(&source, false, Some(2), false, false, &["Full dialogue"]);
    let index_path = dir.path().join("by-index.srt");
    let language_path = dir.path().join("by-language.srt");
    let chosen = run(request(&source, &index_path)).await;
    let mut tagged = request(&source, &language_path);
    tagged.stream_index = None;
    tagged.tagged_language = Some("ar".into());
    let automatic = run(tagged).await;
    assert_eq!(automatic["state"], "completed");
    assert_eq!(automatic["stream_index"], chosen["stream_index"]);
    assert_eq!(automatic["sha256"], chosen["sha256"]);
    assert_eq!(automatic["language_selection_evidence"], "matroska_track_headers");
    for (suffix, tags, count) in [
        ("multiple", &["Full dialogue", "Alternate"][..], 2),
        ("limited", &["Signs and Songs"][..], 1),
        ("untagged", &[][..], 1),
    ] {
        let input = dir.path().join(format!("{suffix}.mkv"));
        let output = dir.path().join(format!("{suffix}.srt"));
        fixture_with_tags(&input, false, Some(2), false, false, tags);
        let mut tagged = request(&input, &output);
        tagged.stream_index = None;
        tagged.tagged_language = Some("ar".into());
        let result = run(tagged).await;
        assert_eq!(result["state"], "needs_selection", "{result}");
        assert_eq!(result["tracks"].as_array().unwrap().len(), count);
        assert!(!output.exists());
    }
}

#[tokio::test]
async fn output_no_overwrite_cancel_and_unproven_index_coverage_are_explicit() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("video.mkv");
    let output = dir.path().join("out.srt");
    fixture(&input, false, None, false, false);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancelled = extract_subtitle(
        request(&input, &output),
        &TorrentRuntime::bundled(),
        None,
        cancel,
    )
    .await
    .unwrap();
    assert_eq!(cancelled["state"], "cancelled");
    assert!(!output.exists());
    let result = run(request(&input, &output)).await;
    assert_eq!(result["state"], "completed", "{result}");
    assert_eq!(result["container_packet_count_matches"], false);
    let before = std::fs::read(&output).unwrap();
    assert!(request(&input, &output).validate().is_err());
    assert_eq!(std::fs::read(&output).unwrap(), before);
}

#[tokio::test]
async fn stalled_ranges_respect_deadline_and_leave_no_output() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("out.srt");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (_socket, _) = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
    });
    let req = serde_json::from_value(json!({"source":{"kind":"media","input":{"kind":"download_service","url":format!("http://{address}/video.mkv"),"size_bytes":100000}},"stream_index":1,"output_path":output,"limits":{"timeout_seconds":1,"max_read_bytes":65536}})).unwrap();
    let started = std::time::Instant::now();
    let value = run(req).await;
    assert_eq!(value["state"], "partial");
    assert_eq!(value["reason"], "reference_timeout");
    assert_eq!(value["retry_guidance"]["repeat_identical_request"], false);
    assert_eq!(value["retry_guidance"]["larger_timeout_may_help"], true);
    assert_eq!(
        value["retry_guidance"]["max_larger_budget_retries_per_reference"],
        1
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    assert!(!output.exists());
    server.abort();
    let _ = server.await;
}
