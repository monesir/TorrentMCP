//! Check public sources for releases that satisfy an agent-specified movie watch.
use super::{Entry, failure};
use crate::{
    SearchEngine, SearchLimits, SearchRequest, SearchResult, SearchSource, TorrentReference,
    analysis::{
        AnalysisRequest, Eligibility, ReleaseConstraints, SearchTarget, evaluate_movie_identity,
        filters::{eligibility, evaluate_release, validate_filters},
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, sync::Arc};
use tokio_util::sync::CancellationToken;

const MAX_ACKNOWLEDGED: usize = 4096;
const MAX_RESULTS: usize = 20;
pub(super) const INTERVAL_SECONDS: u64 = 3600;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Start {
        name: String,
        title: String,
        year: u16,
        #[serde(default)]
        aliases: Vec<String>,
        #[serde(default)]
        sources: Vec<String>,
        filters: Vec<ReleaseConstraints>,
    },
    Check {
        name: String,
    },
    Acknowledge {
        name: String,
        release_ids: Vec<String>,
    },
    Stop {
        name: String,
    },
}

#[derive(Serialize, Deserialize)]
struct Watch {
    revision: String,
    search: SearchRequest,
    identity: AnalysisRequest,
    filters: Vec<ReleaseConstraints>,
    acknowledged: BTreeSet<String>,
}

fn release_id(result: &SearchResult) -> String {
    if let TorrentReference::Magnet {
        info_hash_v1: Some(hash),
        ..
    } = &result.reference
    {
        return hash.to_ascii_lowercase();
    }
    format!("{:x}", Sha256::digest(result.reference.uri().as_bytes()))
}

fn qualifies(result: &SearchResult, watch: &Watch) -> bool {
    let identity = evaluate_movie_identity(result, &watch.identity);
    // An explicit year is required for unattended notifications, to avoid
    // repeatedly alerting for an earlier same-title film.
    identity.iter().any(|criterion| criterion.field == "year")
        && eligibility(&identity) == Eligibility::Eligible
        && watch
            .filters
            .iter()
            .any(|filter| evaluate_release(result, filter).0 == Eligibility::Eligible)
}

fn valid_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64)
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9'|b'a'..=b'f'))
}

async fn run(
    input: Value,
    sources: &[Arc<dyn SearchSource>],
    cancel: CancellationToken,
) -> Result<Value, String> {
    let request: Request =
        serde_json::from_value(input).map_err(|_| "Invalid movie_radar request")?;
    let name = match &request {
        Request::Start { name, .. }
        | Request::Check { name }
        | Request::Acknowledge { name, .. }
        | Request::Stop { name } => name,
    };
    let entry = Entry::open("movies", name)?;
    if cancel.is_cancelled() {
        return Ok(json!({"state":"cancelled"}));
    }
    match request {
        Request::Start {
            title,
            year,
            aliases,
            sources: chosen,
            filters,
            ..
        } => {
            if !(1..=8).contains(&filters.len()) || chosen.len() > 32 {
                return Err(
                    "Specify 1..8 alternative release filters and up to 32 search sources".into(),
                );
            }
            for filter in &filters {
                validate_filters(filter).map_err(|error| error.to_string())?;
                if filter.formats.is_empty() && filter.release_sources.is_empty() {
                    return Err("Each filter needs allowed formats or release_sources".into());
                }
            }
            let query = format!("{title} {year}");
            let search = SearchRequest {
                query,
                category: "movies".into(),
                sources: chosen,
            };
            let identity = AnalysisRequest {
                target: SearchTarget {
                    title,
                    year: Some(year),
                    aliases,
                    ..SearchTarget::default()
                },
                ..AnalysisRequest::default()
            };
            identity.validate().map_err(|error| error.to_string())?;
            let engine = SearchEngine::new(sources.to_vec(), SearchLimits::default())
                .map_err(|error| error.to_string())?;
            engine
                .selected_source_ids(&search)
                .map_err(|error| error.to_string())?;
            if let Some(previous) = entry.read::<Watch>()? {
                return Ok(json!({"state":"watching","already_watching":true,
                    "title":previous.identity.target.title,"year":previous.identity.target.year,
                    "filters":previous.filters,"poll_interval_seconds":INTERVAL_SECONDS}));
            }
            let watch = Watch {
                revision: super::super::local_job::next_job_id(),
                search,
                identity,
                filters,
                acknowledged: BTreeSet::new(),
            };
            entry.save(&watch)?;
            Ok(
                json!({"state":"watching","title":watch.identity.target.title,
                "year":year,"filters":watch.filters,"poll_interval_seconds":INTERVAL_SECONDS}),
            )
        }
        Request::Check { name } => {
            let watch = entry
                .read::<Watch>()?
                .ok_or("Start this movie radar first")?;
            drop(entry);
            let engine = SearchEngine::new(sources.to_vec(), SearchLimits::default())
                .map_err(|error| error.to_string())?;
            let report = engine
                .search(watch.search.clone(), cancel.clone())
                .await
                .map_err(|error| error.to_string())?;
            if cancel.is_cancelled() {
                return Ok(json!({"state":"cancelled"}));
            }
            let current = Entry::open("movies", &name)?;
            let current = current
                .read::<Watch>()?
                .filter(|current| current.revision == watch.revision)
                .ok_or("Movie watch was stopped or replaced during search")?;
            let mut notified = BTreeSet::new();
            let mut releases = Vec::new();
            let mut pending = 0;
            for result in report.results {
                if !qualifies(&result, &watch) {
                    continue;
                }
                let id = release_id(&result);
                if current.acknowledged.contains(&id) || !notified.insert(id.clone()) {
                    continue;
                }
                pending += 1;
                if releases.len() < MAX_RESULTS {
                    releases.push(
                        json!({"release_id":id,"title":result.title,"reference":result.reference}),
                    );
                }
            }
            Ok(
                json!({"state":"completed","title":watch.identity.target.title,"year":watch.identity.target.year,
                "new_releases":releases,"pending_count":pending,"partial":report.partial,
                "sources":report.sources,"evidence":"release_name_claims","poll_interval_seconds":INTERVAL_SECONDS}),
            )
        }
        Request::Acknowledge { release_ids, .. } => {
            if !(1..=MAX_RESULTS).contains(&release_ids.len())
                || !release_ids.iter().all(|id| valid_id(id))
            {
                return Err("Supply up to 20 release IDs from a check".into());
            }
            let mut watch = entry
                .read::<Watch>()?
                .ok_or("Start this movie radar first")?;
            let before = watch.acknowledged.len();
            watch.acknowledged.extend(release_ids);
            let total = watch.acknowledged.len();
            if total > MAX_ACKNOWLEDGED {
                return Err("Movie watch acknowledgment history is full".into());
            }
            entry.save(&watch)?;
            Ok(json!({"state":"completed","acknowledged":total-before}))
        }
        Request::Stop { .. } => entry.stop(),
    }
}

pub(crate) async fn call(
    input: Value,
    sources: &[Arc<dyn SearchSource>],
    cancel: CancellationToken,
) -> Value {
    run(input, sources, cancel).await.unwrap_or_else(failure)
}

pub(crate) fn schema() -> Value {
    json!({"type":"object","properties":{
        "action":{"enum":["start","check","acknowledge","stop"]},
        "name":{"type":"string","pattern":"^[a-z0-9-]{1,64}$"},
        "title":{"type":"string"},"year":{"type":"integer","minimum":1880,"maximum":2100},
        "aliases":{"type":"array","items":{"type":"string"}},
        "sources":{"type":"array","items":{"type":"string"}},
        "filters":{"type":"array","minItems":1,"maxItems":8,"items":crate::analysis::filters::schema(),
            "description":"Alternative strict filters (OR across rows). Each needs formats or release_sources."},
        "release_ids":{"type":"array","items":{"type":"string"},"maxItems":20}},
        "required":["name","action"],"additionalProperties":false})
}

#[cfg(test)]
#[test]
fn requires_the_movie_year_and_any_one_approved_release_filter() {
    let search = SearchRequest {
        query: "Example 2026".into(),
        category: "movies".into(),
        sources: vec![],
    };
    let identity = AnalysisRequest {
        target: SearchTarget {
            title: "Example".into(),
            year: Some(2026),
            ..SearchTarget::default()
        },
        ..AnalysisRequest::default()
    };
    let filters = vec![
        ReleaseConstraints {
            formats: vec!["webdl".into()],
            ..ReleaseConstraints::default()
        },
        ReleaseConstraints {
            release_sources: vec!["bluray".into()],
            ..ReleaseConstraints::default()
        },
    ];
    let watch = Watch {
        revision: "fixture".into(),
        search,
        identity,
        filters,
        acknowledged: BTreeSet::new(),
    };
    let candidate = |title: &str| {
        let hash = "ab".repeat(20);
        SearchResult {
            title: title.into(),
            observations: vec![],
            reference: TorrentReference::Magnet {
                uri: format!("magnet:?xt=urn:btih:{hash}"),
                info_hash_v1: Some(hash),
            },
        }
    };
    assert!(qualifies(&candidate("Example.2026.1080p.WEB-DL"), &watch));
    assert!(qualifies(
        &candidate("Example.2026.1080p.BluRay.REMUX"),
        &watch
    ));
    assert!(!qualifies(&candidate("Example.2026.1080p.CAM"), &watch));
    assert!(!qualifies(&candidate("Example.1999.1080p.WEB-DL"), &watch));
    assert!(!qualifies(&candidate("Example.1080p.WEB-DL"), &watch));
}
