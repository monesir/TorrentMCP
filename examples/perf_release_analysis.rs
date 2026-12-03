use serde_json::json;
use sha2::{Digest, Sha256};
use std::{hint::black_box, time::Instant};
use torrent_search::{
    SearchReport, SearchResult, SourceObservation, TorrentReference,
    analysis::{AnalysisRequest, analyze_report},
};

fn main() {
    let mode = std::env::args()
        .nth(1)
        .expect("pass strict or unrestricted");
    let iterations: usize = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "14".into())
        .parse()
        .unwrap();
    let mut request = json!({
        "target":{"title":"Northern Lights","aliases":["Aurora Borealis","أضواء الشمال","北極光"]},
        "preferences":{"resolutions":[2160,1080],"formats":["remux","webdl"],"codecs":["hevc","h264"]}
    });
    if mode == "strict" {
        request["filters"] = json!({"resolutions":[2160],"formats":["remux"]});
    } else {
        assert_eq!(mode, "unrestricted");
    }
    let request: AnalysisRequest = serde_json::from_value(request).unwrap();
    let results: Vec<_> = (0..1200)
        .map(|idx| {
            let work = [
                "Northern_Lights",
                "Aurora Borealis",
                "أضواء الشمال",
                "北極光",
                "www.Example.org - Northern Lights",
                "[Group] Northern Lights",
            ][idx % 6];
            let format = if idx % 11 == 0 {
                "2160p BluRay REMUX HEVC"
            } else {
                "1080p WEB-DL x264"
            };
            let title = format!("{work} (2024) {format} DTS-HD MA 5.1 -Group{idx}");
            SearchResult {
                reference: TorrentReference::Magnet {
                    uri: format!("magnet:?xt=urn:btih:{idx:040x}"),
                    info_hash_v1: Some(format!("{idx:040x}")),
                },
                observations: vec![SourceObservation {
                    source_id: "fixture".into(),
                    title: title.clone(),
                    raw_title: None,
                    site_url: "https://example.org/".into(),
                    description_url: None,
                    size_bytes: Some(2_000_000_000),
                    seeders: Some((idx % 70) as u64),
                    leechers: None,
                    published_unix: None,
                    observed_at_unix: 0,
                }],
                title,
            }
        })
        .collect();
    let prepare = || SearchReport {
        schema_version: 1,
        query: "Northern Lights".into(),
        category: "movies".into(),
        partial: false,
        sources: vec![],
        results: results.clone(),
    };
    let sample = analyze_report(prepare(), request.clone()).unwrap();
    let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&sample).unwrap()));
    let mut nanos = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let input = prepare();
        let options = request.clone();
        let begin = Instant::now();
        let output = analyze_report(input, options).unwrap();
        nanos.push(begin.elapsed().as_nanos());
        black_box(output);
    }
    println!(
        "{}",
        json!({"mode":mode,"rows":sample.results.len(),"sha256":digest,"nanos":nanos})
    );
}
