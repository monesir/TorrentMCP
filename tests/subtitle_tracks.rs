//! Track metadata is usable without AV packets, FFprobe, or subtitle extraction.
use serde_json::json;
use std::{
    io::{Seek, SeekFrom, Write},
    time::Instant,
};
use tokio::{io::AsyncReadExt, net::TcpListener};
use tokio_util::sync::CancellationToken;
use torrent_search::{
    media::subtitles::{SubtitleTracksRequest, list_tracks},
    torrent::TorrentRuntime,
};

fn element(id: u64, bytes: &[u8]) -> Vec<u8> {
    let id = id.to_be_bytes();
    let first = id.iter().position(|value| *value != 0).unwrap();
    [
        id[first..].to_vec(),
        ((1u64 << 56) | bytes.len() as u64).to_be_bytes().to_vec(),
        bytes.to_vec(),
    ]
    .concat()
}
fn number(id: u64, value: u64) -> Vec<u8> {
    element(id, &value.to_be_bytes())
}
fn track(number_value: u64, kind: u64, codec: &str, extra: Vec<u8>) -> Vec<u8> {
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
}
fn request(path: &std::path::Path) -> SubtitleTracksRequest {
    serde_json::from_value(json!({"source":{"kind":"media","input":{"kind":"local_file","path":path}},"limits":{"max_read_bytes":65536,"timeout_seconds":2}})).unwrap()
}

#[tokio::test]
async fn sparse_font_is_skipped_and_global_indices_tags_and_unsupported_subtitles_are_preserved() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("headers-only.mkv");
    let tracks = element(
        0x1654ae6b,
        &[
            track(70, 99, "ignored", vec![]),
            track(9, 1, "V_MPEG4/ISO/AVC", vec![]),
            track(15, 2, "A_AAC", vec![]),
            track(
                27,
                17,
                "S_TEXT/ASS",
                [
                    element(0x22b59c, b"eng"),
                    element(0x536e, b"Signs & Songs"),
                    number(0x55aa, 1),
                ]
                .concat(),
            ),
            track(
                28,
                17,
                "S_TEXT/UTF8",
                [
                    element(0x22b59c, b"ara"),
                    element(0x536e, b"Dialogue"),
                    number(0x88, 0),
                ]
                .concat(),
            ),
            track(29, 17, "S_HDMV/PGS", vec![]),
        ]
        .concat(),
    );
    let ebml = element(0x1a45dfa3, &element(0x4282, b"matroska"));
    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(&ebml).unwrap();
    file.write_all(&[0x18, 0x53, 0x80, 0x67, 1, 255, 255, 255, 255, 255, 255, 255])
        .unwrap();
    // A 64 MiB attachment precedes Tracks; only its header needs reading.
    let font_size = 64 * 1024 * 1024u64;
    let attachment_header = [
        vec![0x19, 0x41, 0xa4, 0x69],
        ((1u64 << 56) | font_size).to_be_bytes().to_vec(),
    ]
    .concat();
    file.write_all(&attachment_header).unwrap();
    file.seek(SeekFrom::Current(font_size as i64)).unwrap();
    file.write_all(&tracks).unwrap();
    file.write_all(&element(0x1f43b675, &[])).unwrap();
    drop(file);
    let original_size = std::fs::metadata(&path).unwrap().len();
    let result = list_tracks(
        request(&path),
        &TorrentRuntime::bundled(),
        None,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result["state"], "completed");
    assert_eq!(result["evidence_source"], "matroska_track_headers");
    assert!(result["read_bytes_charged"].as_u64().unwrap() < 16384);
    let tracks = result["tracks"].as_array().unwrap();
    assert_eq!(tracks.len(), 3);
    assert_eq!(tracks[0]["index"], 2);
    assert_eq!(tracks[0]["track_number"], 27);
    assert_eq!(tracks[0]["title"], "Signs & Songs");
    assert_eq!(tracks[0]["language"], "en");
    assert_eq!(tracks[0]["dispositions"], json!(["default", "forced"]));
    assert_eq!(tracks[1]["index"], 3);
    assert_eq!(tracks[1]["language"], "ar");
    assert_eq!(tracks[1]["dispositions"], json!([]));
    assert_eq!(tracks[1]["sample_comparison_supported"], true);
    assert_eq!(tracks[2]["codec"], "hdmv_pgs_subtitle");
    assert_eq!(tracks[2]["sample_comparison_supported"], false);
    assert_eq!(tracks[2]["language_basis"], "matroska_default");
    assert_eq!(result["selection_applied"], false);
    assert_eq!(std::fs::metadata(path).unwrap().len(), original_size);
}

#[tokio::test]
async fn unsupported_input_stays_explicit_and_cancellation_does_not_open_missing_file() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("not-matroska.wav");
    std::fs::write(&path, b"RIFF controlled unsupported container").unwrap();
    let result = list_tracks(
        request(&path),
        &TorrentRuntime::bundled(),
        None,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result["state"], "partial");
    assert_eq!(result["reason"], "subtitle_track_headers_unsupported");
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = list_tracks(
        request(&temp.path().join("missing.mkv")),
        &TorrentRuntime::bundled(),
        None,
        cancel,
    )
    .await
    .unwrap();
    assert_eq!(result["state"], "cancelled");
    assert_eq!(result["read_bytes_charged"], 0);
}

#[tokio::test]
async fn track_discovery_does_not_scan_later_elements_or_wait_for_the_first_media_cluster() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("tracks-before-large-metadata.mkv");
    let tracks = element(0x1654ae6b, &track(1, 17, "S_TEXT/ASS", vec![]));
    let mut bytes = [
        element(0x1a45dfa3, &element(0x4282, b"matroska")),
        vec![0x18, 0x53, 0x80, 0x67, 1, 255, 255, 255, 255, 255, 255, 255],
        tracks,
    ]
    .concat();
    // Each padding header is beyond the reader's small cache. Scanning these
    // irrelevant elements exhausts 64 KiB; track discovery needs the first range.
    for _ in 0..64 {
        bytes.extend(element(0xec, &vec![0; 8192]));
    }
    bytes.extend(element(0x1f43b675, &[]));
    std::fs::write(&path, bytes).unwrap();
    let result = list_tracks(
        request(&path),
        &TorrentRuntime::bundled(),
        None,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result["state"], "completed");
    assert_eq!(result["tracks"][0]["index"], 0);
    assert_eq!(result["read_bytes_charged"], 4096);
    assert_eq!(result["read_requests"], 1);
}

#[tokio::test]
async fn a_stalled_range_server_obeys_the_whole_request_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut bytes = [0; 4096];
        let _ = stream.read(&mut bytes).await;
        tokio::time::sleep(std::time::Duration::from_secs(20)).await;
    });
    let request: SubtitleTracksRequest = serde_json::from_value(json!({"source":{"kind":"media","input":{"kind":"download_service","url":format!("http://{address}/video"),"size_bytes":4096}},"limits":{"timeout_seconds":1,"max_read_bytes":65536}})).unwrap();
    let started = Instant::now();
    let result = list_tracks(
        request,
        &TorrentRuntime::bundled(),
        None,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result["state"], "partial");
    assert_eq!(result["reason"], "reference_timeout");
    assert!(started.elapsed().as_secs_f64() < 2.5);
    server.abort();
    let _ = server.await;
}
