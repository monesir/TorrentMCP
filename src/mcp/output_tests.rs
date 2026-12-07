use super::*;

#[test]
fn native_compaction_keeps_evidence_selection_errors_and_track_identity() {
    let media = json!({"schema_version":1,"format":{"name":"matroska",
        "duration_seconds":10,"overall_bitrate_bps":{"value":100,"basis":"ffprobe_format"}},
        "selection":{"selected_stream_indices":[3],"changes_applied":false},
        "read_budget_bytes":4096,"read_requests":2,"inspection_scope":"bounded_header_probe",
        "quality_anomaly_flags":[{"code":"vfr","state":"suspected"}],
        "limitations":["visual_quality_not_measured"],"streams":[
            {"index":3,"kind":"audio","language":"ja","channels":6,"codec":"dts",
             "color_space":"bt709","dispositions":{"default":true,"forced":false},
             "payload_size_bytes":{"value":0,"basis":"container_statistics_tag"},
             "bitrate_bps":{"value":null,"basis":"unknown"},
             "tags":{"NUMBER_OF_BYTES":"0","NUMBER_OF_FRAMES":"10","CUSTOM":"keep"}},
            {"index":4,"kind":"subtitle","codec":"hdmv_pgs_subtitle","language":"ar",
             "subtitle_format":"image","dispositions":{"forced":true}},
            {"index":5,"kind":"attachment","tags":{"filename":"font.ttf"}}]});
    let mut result = json!({"state":"completed","stream":{"file_id":"7","size_bytes":90},
        "identity_evidence":"provider_manifest_not_content_hash","media":media,
        "diagnostic":{"retryable":false},"error":{"code":"partial","message":"keep"}});
    compact_native("inspect_stream", &mut result);
    let compact = &result["media"];
    for key in [
        "selection",
        "read_budget_bytes",
        "read_requests",
        "inspection_scope",
        "quality_anomaly_flags",
        "limitations",
    ] {
        assert_eq!(compact[key], media[key]);
    }
    assert_eq!(compact["attachments"], 1);
    assert_eq!(compact["streams"][0]["payload_size_bytes"], 0);
    assert_eq!(
        compact["streams"][0]["measurement_basis"]["payload_size_bytes"],
        "container_statistics_tag"
    );
    assert!(compact["streams"][0].get("bitrate_bps").is_none());
    assert_eq!(compact["streams"][0]["tags"]["CUSTOM"], "keep");
    assert_eq!(compact["streams"][0]["dispositions"], json!(["default"]));
    assert_eq!(compact["streams"][1]["subtitle_format"], "image");
    assert_eq!(result["stream"]["file_id"], "7");
    assert_eq!(result["error"]["code"], "partial");
    assert_eq!(result["diagnostic"]["retryable"], false);
    let once = result.clone();
    compact_native("inspect_stream", &mut result);
    assert_eq!(result, once);
}

#[test]
fn search_compaction_preserves_magnet_resolution_cache_and_conflicts() {
    let uri = "magnet:?xt=urn:btih:0123456789012345678901234567890123456789&dn=Film+1080p&tr=udp%3A%2F%2Ftracker.invalid%3A80&ws=https%3A%2F%2Fseed.invalid%2F";
    let reference = json!({"kind":"magnet","uri":uri,"info_hash_v1":"0123456789012345678901234567890123456789"});
    let mut value = json!({"state":"completed","next_cursor":"a:2","retry_cursor":"a:1",
        "result":{"partial":false,"source_failures":{"timeout":["x"]},"results":[
            {"title":"Film 1080p","reference":reference,"size_bytes":0,"seeders":0,
             "cache":{"state":"unknown","cached":false},"eligibility":"excluded",
             "problems":["resolution: conflict"],"claimed":{"resolution":[720,1080]}}]}});
    compact_native("search_page", &mut value);
    let row = &value["result"]["results"][0];
    let short = url::Url::parse(row["reference"]["uri"].as_str().unwrap()).unwrap();
    assert!(!short.query_pairs().any(|(key, _)| key == "dn"));
    assert_eq!(short.as_str(), uri.replace("&dn=Film+1080p", ""));
    let original = url::Url::parse(uri).unwrap();
    let expected: Vec<_> = original
        .query_pairs()
        .filter(|(key, _)| key != "dn")
        .collect();
    assert_eq!(short.query_pairs().collect::<Vec<_>>(), expected);
    assert!(row["reference"].get("info_hash_v1").is_none());
    let mut reference: crate::TorrentReference =
        serde_json::from_value(row["reference"].clone()).unwrap();
    crate::torrent::complete_reference(&mut reference);
    crate::torrent::validate_reference(&reference).unwrap();
    assert_eq!(
        serde_json::to_value(reference).unwrap()["info_hash_v1"],
        "0123456789012345678901234567890123456789"
    );
    assert_eq!(row["cache"], json!({"state":"unknown","cached":false}));
    assert_eq!(row["claimed"]["resolution"], json!([720, 1080]));
    assert_eq!(value["next_cursor"], "a:2");
    let once = value.clone();
    compact_native("search_page", &mut value);
    assert_eq!(value, once);
}

#[test]
fn search_compaction_keeps_separate_identity_when_it_is_not_an_exact_duplicate() {
    let hash = "0123456789012345678901234567890123456789";
    let wrong = "f".repeat(40);
    for uri in [
        format!("magnet:?xt=urn:btih:{wrong}"),
        format!("magnet:?xt=urn:btih:{hash}&xt=urn:btih:{wrong}"),
        format!("magnet:?xt=urn:btmh:1220{}", "a".repeat(64)),
    ] {
        let reference = json!({"kind":"magnet","uri":uri,"info_hash_v1":hash});
        let mut response = json!({"result":{"results":[{"title":"Film","reference":reference}]}});
        compact_native("search_page", &mut response);
        assert_eq!(response["result"]["results"][0]["reference"], reference);
    }
}

#[test]
fn full_native_view_and_input_controls_are_lossless() {
    let original =
        json!({"state":"completed","media":{"streams":[{"tags":{"BPS":"10"}}]},"empty":null});
    let reply = native_view_result("inspect_stream", original.clone(), View::Full).into_wire();
    assert_eq!(reply["structuredContent"], original);
    assert_eq!(
        serde_json::from_str::<Value>(reply["content"][0]["text"].as_str().unwrap()).unwrap(),
        original
    );
    let (arguments, view) = take_view(json!({"cursor":"a:2","view":"compact"})).unwrap();
    assert_eq!(arguments, json!({"cursor":"a:2"}));
    assert!(view == View::Compact);
    assert!(take_view(json!({"view":"wrong"})).is_err());
    for name in [
        "search_page",
        "search_status",
        "inspect_stream",
        "provider_files",
        "torrentio_streams",
    ] {
        let definitions = tools();
        let tool = definitions
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap();
        assert_eq!(
            tool["inputSchema"]["properties"]["view"]["enum"],
            json!(["compact", "full"])
        );
    }
}

#[test]
fn batch_retains_the_original_numeric_evidence_and_error_text() {
    let evidence = json!({
        "elapsed_ms": 125,
        "candidate": {"score": 0.9999999999999885_f64, "reference_id": "exact"},
        "matches": [9_007_199_254_740_993_u64]
    });
    let (failed, payload) = ToolReply::json(evidence.clone(), false, false).into_batch();
    assert!(!failed);
    assert_eq!(payload, evidence);
    let (failed, message) = tool_error("Missing exact file id").into_batch();
    assert!(failed);
    assert_eq!(message, "Missing exact file id");
}

#[test]
fn repeated_tool_discovery_reuses_identical_schema() {
    let count = 64;
    let expected = tools();
    let start = std::time::Instant::now();
    for _ in 0..count {
        std::hint::black_box(build_tool_definitions());
    }
    let rebuilt_us = start.elapsed().as_micros();
    let start = std::time::Instant::now();
    for _ in 0..count {
        assert!(std::ptr::eq(expected, std::hint::black_box(tools())));
    }
    let reused_us = start.elapsed().as_micros();
    assert_eq!(expected, &build_tool_definitions());
    println!("schema_discovery_count={count} rebuilt_us={rebuilt_us} reused_us={reused_us}");
}

#[test]
fn batch_groups_only_identical_media_reads_and_preserves_aliases() {
    let calls = read_batch_input(json!({"calls":[
        {"id":"audio","tool":"subtitle_tracks","arguments":{"source":{"id":1}}},
        {"id":"different","tool":"subtitle_tracks","arguments":{"source":{"id":2}}},
        {"id":"subtitles","tool":"subtitle_tracks","arguments":{"source":{"id":1}}},
        {"id":"initial","tool":"execution_status","arguments":{"job_id":"job"}},
        {"id":"latest","tool":"execution_status","arguments":{"job_id":"job"}},
        {"id":"fresh1","tool":"compare_subtitles","arguments":{"comparison":{"refresh_reference":true}}},
        {"id":"fresh2","tool":"compare_subtitles","arguments":{"comparison":{"refresh_reference":true}}}
    ]})).unwrap();
    let groups = group_identical_reads(calls);
    assert_eq!(groups.len(), 6);
    assert_eq!(groups[0].outputs, vec![(0, "audio".into()), (2, "subtitles".into())]);
    assert_eq!(groups[1].outputs, vec![(1, "different".into())]);
    assert!(groups[2..].iter().all(|group| group.outputs.len() == 1));
}

/// Feed identical saved real responses into the presentation layer, without any
/// network requests. Used by scripts/measure-mcp-output.py for token accounting.
#[test]
#[ignore = "requires TORRENTX_OUTPUT_FIXTURES and TORRENTX_OUTPUT_SNAPSHOTS"]
fn write_output_snapshots() {
    let input = std::path::PathBuf::from(std::env::var("TORRENTX_OUTPUT_FIXTURES").unwrap());
    let output = std::path::PathBuf::from(std::env::var("TORRENTX_OUTPUT_SNAPSHOTS").unwrap());
    std::fs::create_dir_all(&output).unwrap();
    for entry in std::fs::read_dir(input).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let tool = path.file_stem().unwrap().to_str().unwrap();
        let mut value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        if matches!(
            tool,
            "search" | "find" | "torrent_files" | "inspect_media" | "inspect_torrent"
        ) {
            compact_response(tool, &mut value, 200, 200);
        } else {
            compact_native(tool, &mut value);
        }
        std::fs::write(
            output.join(path.file_name().unwrap()),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
    }
}

/// Deterministic presentation workload for paired release builds.
#[test]
#[ignore = "performance benchmark; run explicitly with --nocapture"]
fn bench_catalog_compaction() {
    use sha2::{Digest, Sha256};
    use std::{hint::black_box, time::Instant};

    let files: Vec<_> = (0..10_000).map(|id| {
        let (ext, kind) = [("mkv","video"),("ass","subtitle"),("flac","audio"),("txt","other")][id % 4];
        json!({"id":id,"path":format!("Season/{id}.{ext}"),"size_bytes":10_000 + id * 2,"media_kind":kind})
    }).collect();
    let catalog = json!({"name":"Fixture season","info_hash_v1":"a".repeat(40),
        "resolved_reference":{"kind":"magnet","uri":format!("magnet:?xt=urn:btih:{}", "a".repeat(40))},"files":files});
    let case = std::env::var("TORRENTX_CATALOG_BENCH").unwrap_or_else(|_| "listing".into());
    let cap = match case.as_str() {
        "listing" => 200,
        "inspection" => 0,
        _ => panic!("Use listing or inspection"),
    };
    let output = compact_torrent(&catalog, cap);
    assert_eq!(output["file_count"], 10_000);
    assert_eq!(output["media_file_count"], 5_000);
    assert_eq!(output["subtitle_file_count"], 2_500);
    let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&output).unwrap()));
    let mut timings = Vec::new();
    for _ in 0..12 {
        let started = Instant::now();
        for _ in 0..15 {
            black_box(compact_torrent(black_box(&catalog), cap));
        }
        timings.push(started.elapsed().as_nanos() / 15);
    }
    println!("{}", json!({"mode":case,"rows":10_000,"sha256":digest,"nanos":timings}));
}
