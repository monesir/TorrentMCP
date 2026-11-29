use serde_json::json;
use sha2::{Digest, Sha256};
use std::{hint::black_box, time::Instant};
use torrent_search::{
    TorrentReference,
    torrent::{TorrentCatalog, TorrentFile, media_kind, sample_files},
};

fn main() {
    let mode = std::env::args().nth(1).expect("pass median or media_kind");
    let repeats: usize = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "12".into())
        .parse()
        .unwrap();
    let hash = "1".repeat(40);
    let reference = TorrentReference::Magnet {
        uri: format!("magnet:?xt=urn:btih:{hash}"),
        info_hash_v1: Some(hash.clone()),
    };
    let extensions = ["mkv", "MP4", "SRT", "sSa", "m2ts", "m4a", "字幕", "unknown"];
    let files: Vec<_> = (0..9_600)
        .map(|id| {
            let path = format!(
                "Season-{}/Episode-{id}.{}",
                id / 24,
                extensions[id % extensions.len()]
            );
            TorrentFile {
                id,
                size_bytes: 750_000_000 + ((id as u64 * 1_009_111) % 500_000_000),
                media_kind: media_kind(&path).into(),
                path,
            }
        })
        .collect();
    let catalog = TorrentCatalog {
        schema_version: 1,
        source_reference: reference.clone(),
        resolved_reference: reference,
        info_hash_v1: hash,
        name: Some("Synthetic catalog".into()),
        files,
    };
    let mut times = Vec::with_capacity(repeats);
    let (rows, digest) = match mode.as_str() {
        "median" => {
            let ids = sample_files(&catalog, 1);
            for _ in 0..repeats {
                let start = Instant::now();
                for _ in 0..100 {
                    black_box(sample_files(black_box(&catalog), 1));
                }
                times.push(start.elapsed().as_nanos() / 100);
            }
            (ids.len(), Sha256::digest(serde_json::to_vec(&ids).unwrap()))
        }
        "media_kind" => {
            let mut digest = Sha256::new();
            for entry in &catalog.files {
                digest.update(media_kind(&entry.path).as_bytes());
                digest.update([0]);
            }
            for _ in 0..repeats {
                let start = Instant::now();
                for _ in 0..50 {
                    for entry in &catalog.files {
                        black_box(media_kind(black_box(&entry.path)));
                    }
                }
                times.push(start.elapsed().as_nanos() / 50);
            }
            (catalog.files.len(), digest.finalize())
        }
        _ => panic!("unknown mode"),
    };
    println!(
        "{}",
        json!({"mode":mode, "rows":rows,"sha256":format!("{digest:x}"),"nanos":times})
    );
}
