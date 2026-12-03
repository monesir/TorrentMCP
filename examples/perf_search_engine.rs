use async_trait::async_trait;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{hint::black_box, sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;
use torrent_search::{
    SearchEngine, SearchError, SearchLimits, SearchRequest, SearchResult, SearchSource,
    SourceDescriptor, SourceObservation, SourceOutcome, SourceReport, SourceStatus,
    TorrentReference,
};

struct FixtureSource {
    descriptor: SourceDescriptor,
    rows: Vec<SearchResult>,
}

#[async_trait]
impl SearchSource for FixtureSource {
    fn descriptor(&self) -> &SourceDescriptor {
        &self.descriptor
    }

    async fn search(
        &self,
        _: &SearchRequest,
        _: &SearchLimits,
        _: CancellationToken,
    ) -> SourceOutcome {
        SourceOutcome {
            report: SourceReport {
                source_id: self.descriptor.id.clone(),
                status: SourceStatus::Completed,
                elapsed_ms: 0,
                result_count: self.rows.len(),
                limited: false,
                error: None,
                queried_category: None,
                failure_kind: None,
                search_route: None,
            },
            results: self.rows.clone(),
        }
    }

    async fn resolve(
        &self,
        _: &str,
        _: &SearchLimits,
        _: CancellationToken,
    ) -> Result<TorrentReference, SearchError> {
        unreachable!("fixture search does not resolve references")
    }
}

fn fixture(source: usize, count: usize) -> Arc<dyn SearchSource> {
    let id = format!("source{source:02}");
    let descriptor: SourceDescriptor = serde_json::from_value(json!({
        "id":id,"name":id,"site_url":"https://example.org","categories":["all"],"resolves_http":false
    })).unwrap();
    let rows = (0..count)
        .map(|position| {
            let index = (position * 719 + source * 337) % count;
            let title = format!(
                "Northern Lights S{:02}E{:02} 1080p WEB-DL",
                index / 24,
                index % 24
            );
            let observation = SourceObservation {
                source_id: id.clone(),
                title: title.clone(),
                raw_title: None,
                site_url: "https://example.org".into(),
                description_url: None,
                size_bytes: Some(1_000_000_000),
                seeders: (index % 13 != 0).then_some(((index * 43 + source * 17) % 1500) as u64),
                leechers: None,
                published_unix: None,
                observed_at_unix: 0,
            };
            SearchResult {
                reference: TorrentReference::Magnet {
                    uri: format!("magnet:?xt=urn:btih:{index:040x}"),
                    info_hash_v1: Some(format!("{index:040x}")),
                },
                observations: vec![observation],
                title,
            }
        })
        .collect();
    Arc::new(FixtureSource { descriptor, rows })
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mode = std::env::args()
        .nth(1)
        .expect("pass mixed_sources or single_source");
    let repeats: usize = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "12".into())
        .parse()
        .unwrap();
    let (sources, count) = match mode.as_str() {
        "mixed_sources" => (20, 400),
        "single_source" => (1, 400),
        _ => panic!("invalid mode"),
    };
    let engine = SearchEngine::new(
        (0..sources).map(|source| fixture(source, count)).collect(),
        SearchLimits::default(),
    )
    .unwrap();
    let request: SearchRequest =
        serde_json::from_value(json!({"query":"Northern Lights","category":"all"})).unwrap();
    let started = engine
        .search(request.clone(), CancellationToken::new())
        .await
        .unwrap();
    let digest = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&started).unwrap())
    );
    let mut times = Vec::with_capacity(repeats);
    for _ in 0..repeats {
        let begin = Instant::now();
        let report = engine
            .search(request.clone(), CancellationToken::new())
            .await
            .unwrap();
        times.push(begin.elapsed().as_nanos());
        black_box(report);
    }
    println!(
        "{}",
        json!({"mode":mode,"rows":started.results.len(),"sha256":digest,"nanos":times})
    );
}
