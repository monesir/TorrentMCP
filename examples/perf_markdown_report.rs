use serde_json::json;
use sha2::{Digest, Sha256};
use std::{hint::black_box, time::Instant};
use torrent_search::markdown::render;

fn main() {
    let mode = std::env::args().nth(1).expect("pass simple or escaped");
    let repeats: usize = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "12".into())
        .parse()
        .unwrap();
    let site = match mode.as_str() {
        "simple" => "Fixture",
        "escaped" => r"[Fixture]&<malformed>|\`_",
        _ => panic!("unknown mode"),
    };
    let rows: Vec<_> = (0..1_500).map(|position| json!({
        "title": format!("أضواء الشمال {} {site} Episode {position} 1080p HEVC", "North".repeat(5)),
        "reference": {"kind":"magnet","uri":format!("magnet:?xt=urn:btih:{position:040x}")},
        "observations":[{"source_id":site,"size_bytes":2_000_000_000u64,"seeders":15}],
        "eligibility":"eligible"
    })).collect();
    let report = json!({"schema_version":1,"query":"Northern Lights","category":"tv","results":rows,"sources":[]});
    let first = render(&report).unwrap();
    assert!(first.contains(site) || first.contains("&#91;Fixture&#93;"));
    let mut times = Vec::with_capacity(repeats);
    for _ in 0..repeats {
        let start = Instant::now();
        let rendered = render(black_box(&report)).unwrap();
        times.push(start.elapsed().as_nanos());
        black_box(rendered);
    }
    println!(
        "{}",
        json!({"mode":mode,"rows":rows.len(),"sha256":format!("{:x}",Sha256::digest(&first)),
                         "nanos":times})
    );
}
