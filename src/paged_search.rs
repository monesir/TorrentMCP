//! Agent-controlled traversal with replay of the last successful page.
use crate::{
    SearchRequest, SearchSource, SourceOutcome, SourceReport, SourceStatus,
    analysis::{AnalysisRequest, analyze_report},
    torbox_cache::{SearchCache, enrich_search},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

static NEXT: AtomicU64 = AtomicU64::new(1);
const TTL: Duration = Duration::from_secs(600);
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    search: SearchRequest,
    analysis: AnalysisRequest,
    cache: Option<SearchCache>,
    #[serde(default = "timeout")]
    timeout_seconds: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        SearchError, SearchLimits, SearchResult, SourceDescriptor, TorrentReference,
        sources::SearchPage,
    };
    use async_trait::async_trait;
    struct Fixture {
        descriptor: SourceDescriptor,
        calls: Mutex<Vec<u32>>,
    }
    #[async_trait]
    impl SearchSource for Fixture {
        fn descriptor(&self) -> &SourceDescriptor {
            &self.descriptor
        }
        fn supports_pages(&self) -> bool {
            true
        }
        async fn search_page(
            &self,
            _: &SearchRequest,
            page: u32,
        ) -> Result<SearchPage, SearchError> {
            self.calls.lock().unwrap().push(page);
            let rows = if page == 1 {
                vec![(1, "Work.1080p.WEB-DL")]
            } else {
                vec![(1, "Work.2160p.BluRay.REMUX")]
            };
            Ok(SearchPage {
                results: rows
                    .into_iter()
                    .map(|(id, title)| SearchResult {
                        title: title.into(),
                        reference: TorrentReference::Magnet {
                            uri: format!("magnet:?xt=urn:btih:{id:040x}"),
                            info_hash_v1: Some(format!("{id:040x}")),
                        },
                        observations: vec![],
                    })
                    .collect(),
                has_more: page == 1,
                search_route: None,
            })
        }
        async fn search(
            &self,
            _: &SearchRequest,
            _: &SearchLimits,
            _: CancellationToken,
        ) -> SourceOutcome {
            panic!("Must not restart regular search")
        }
        async fn resolve(
            &self,
            _: &str,
            _: &SearchLimits,
            _: CancellationToken,
        ) -> Result<TorrentReference, SearchError> {
            panic!("No resolution")
        }
    }
    #[tokio::test]
    async fn finds_the_later_filtered_release_and_replays_without_fetching() {
        let fixture = Arc::new(Fixture {
            descriptor: serde_json::from_value(json!({
            "id":"fixture","name":"fixture","site_url":"https://example.org",
            "categories":["all"],"resolves_http":false}))
            .unwrap(),
            calls: Mutex::new(vec![]),
        });
        let sources: Vec<Arc<dyn SearchSource>> = vec![fixture.clone()];
        let pages = Pages::default();
        let start = json!({"search":{"query":"Work","sources":["fixture"]},
            "analysis":{"target":{"title":"Work"},"filters":{"formats":["remux"]}},
            "cache":{"service":"torbox","mode":"off"}});
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let pending = pages.call(start, &sources, cancelled).await;
        assert_eq!(pending["state"], "failed");
        let first = pages
            .call(
                json!({"cursor":pending["retry_cursor"]}),
                &sources,
                CancellationToken::new(),
            )
            .await;
        assert_eq!(first["has_more"], true);
        assert_eq!(first["result"]["results"].as_array().unwrap().len(), 0);
        let second = pages
            .call(
                json!({"cursor":first["next_cursor"]}),
                &sources,
                CancellationToken::new(),
            )
            .await;
        assert_eq!(second["has_more"], false);
        assert_eq!(second["unique_count"], 1);
        assert_eq!(
            second["result"]["results"][0]["title"],
            "Work.2160p.BluRay.REMUX"
        );
        let replay = pages
            .call(
                json!({"cursor":second["retry_cursor"]}),
                &sources,
                CancellationToken::new(),
            )
            .await;
        assert_eq!(replay, second);
        assert_eq!(*fixture.calls.lock().unwrap(), vec![1, 2]);
        let stale = pages
            .call(
                json!({"cursor":first["retry_cursor"]}),
                &sources,
                CancellationToken::new(),
            )
            .await;
        assert_eq!(stale["state"], "failed");
    }

    #[test]
    fn page_identity_matches_web_and_magnet_for_the_same_infohash() {
        let hash = "c".repeat(40);
        let web = json!({"reference":{"uri":format!("https://example.org/download/{}.torrent", hash.to_uppercase())}});
        let magnet = json!({"reference":{"uri":"magnet:?xt=urn:btih:fixture","info_hash_v1":hash}});
        assert_eq!(page_identity(&web), page_identity(&magnet));
    }
}
fn timeout() -> u64 {
    20
}
pub(crate) fn schema(analysis: Value) -> Value {
    json!({"name":"search_page","description":"Fetch one real source page, then continue using next_cursor. Supports native nyaasi, sukebeisi and limetorrents. Initial call requires exactly one search.sources ID and analysis. Continuation accepts only cursor and preserves query, filters and cache. Each batch is ranked separately. Only returned matching rows are deduplicated across pages. Even zero matching results can have another page. Retrying retry_cursor replays the last successful page. Cursors expire after 600 seconds or server restart and can be evicted after eight sessions. Search and release selection remain agent-owned.",
        "inputSchema":{"type":"object","properties":{
            "cursor":{"type":"string"},
            "search":{"type":"object","properties":{"query":{"type":"string"},"category":{"type":"string","default":"all"},"sources":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":1}},"required":["query","sources"],"additionalProperties":false},
            "analysis":analysis,
            "cache":crate::torbox_cache::search_schema(),
            "timeout_seconds":{"type":"integer","minimum":1,"maximum":120,"default":20}},
            "oneOf":[{"required":["cursor"]},{"required":["search","analysis"]}],"additionalProperties":false}})
}
fn page_identity(row: &Value) -> Option<String> {
    let reference = &row["reference"];
    let uri = reference["uri"].as_str()?;
    Some(
        reference["info_hash_v1"].as_str().map(str::to_ascii_lowercase)
            .or_else(|| crate::reference::info_hash_in_url(uri))
            .unwrap_or_else(|| uri.to_owned()),
    )
}

struct State {
    page: u32,
    seen: HashSet<String>,
    seen_bytes: usize,
    last: Option<Value>,
}
struct Session {
    query: Query,
    source: Arc<dyn SearchSource>,
    created: Instant,
    state: tokio::sync::Mutex<State>,
}
#[derive(Default)]
pub(crate) struct Pages(Mutex<HashMap<String, Arc<Session>>>);
impl Pages {
    pub(crate) async fn call(
        &self,
        args: Value,
        sources: &[Arc<dyn SearchSource>],
        cancel: CancellationToken,
    ) -> Value {
        match self.run(args, sources, cancel).await {
            Ok(v) => v,
            Err(e) => json!({"state":"failed","error":e}),
        }
    }
    async fn run(
        &self,
        args: Value,
        sources: &[Arc<dyn SearchSource>],
        cancel: CancellationToken,
    ) -> Result<Value, String> {
        let (id, requested, session) = if args.get("cursor").is_some() {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Continue {
                cursor: String,
            }
            let input: Continue = serde_json::from_value(args).map_err(|e| e.to_string())?;
            let (id, page) = input.cursor.rsplit_once(':').ok_or("Invalid cursor")?;
            let page = page.parse::<u32>().map_err(|_| "Invalid cursor page")?;
            let sessions = self.0.lock().unwrap();
            let session = sessions
                .get(id)
                .filter(|s| s.created.elapsed() < TTL)
                .cloned()
                .ok_or("Cursor expired or unknown; start a new paged search")?;
            (id.to_owned(), page, session)
        } else {
            let mut query: Query = serde_json::from_value(args).map_err(|e| e.to_string())?;
            query.search.validate().map_err(|e| e.to_string())?;
            query.analysis.validate().map_err(|e| e.to_string())?;
            if query.search.sources.len() != 1 || !(1..=120).contains(&query.timeout_seconds) {
                return Err(
                    "Select exactly one search.sources ID and timeout_seconds 1..120".into(),
                );
            }
            let source = sources
                .iter()
                .find(|s| s.descriptor().id == query.search.sources[0])
                .cloned()
                .ok_or("Unknown source")?;
            if !source.supports_pages() {
                return Err(format!(
                    "Pagination unsupported. Supported sources: {}",
                    sources
                        .iter()
                        .filter(|s| s.supports_pages())
                        .map(|s| s.descriptor().id.clone())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            query.search.category = source
                .descriptor()
                .query_category(&query.search.category)
                .into();
            let mut sessions = self.0.lock().unwrap();
            sessions.retain(|_, s| s.created.elapsed() < TTL);
            if sessions.len() >= 8 {
                let oldest = sessions
                    .iter()
                    .min_by_key(|(_, s)| s.created)
                    .unwrap()
                    .0
                    .clone();
                sessions.remove(&oldest);
            }
            let id = format!(
                "p{:x}-{:x}-{:x}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let session = Arc::new(Session {
                query,
                source,
                created: Instant::now(),
                state: tokio::sync::Mutex::new(State {
                    page: 1,
                    seen: HashSet::new(),
                    seen_bytes: 0,
                    last: None,
                }),
            });
            sessions.insert(id.clone(), session.clone());
            (id, 1, session)
        };
        let mut state = session
            .state
            .try_lock()
            .map_err(|_| "Page busy; retry the same cursor")?;
        if requested.checked_add(1) == Some(state.page) {
            return state.last.clone().ok_or_else(|| "No saved page".into());
        }
        if requested != state.page || requested > 1000 {
            return Err("Stale or invalid cursor".into());
        }
        if state.last.as_ref().is_some_and(|v| v["has_more"] == false) {
            return Err("No further pages".into());
        }
        let started = Instant::now();
        let q = &session.query;
        let fetched = tokio::select! {
            biased;
            _=cancel.cancelled()=>Err("Page cancelled".to_owned()),
            result=tokio::time::timeout(Duration::from_secs(q.timeout_seconds),session.source.search_page(&q.search,requested))=>
                result.map_err(|_|"Page timed out".to_owned()).and_then(|result|result.map_err(|e|e.to_string())),
        };
        let page = match fetched {
            Ok(page) => page,
            Err(error) => {
                return Ok(
                    json!({"state":"failed","error":error,"retry_cursor":format!("{id}:{requested}")}),
                );
            }
        };
        if page.results.len() > 200
            || serde_json::to_vec(&page.results)
                .map_err(|e| e.to_string())?
                .len()
                > 2 * 1024 * 1024
        {
            return Err("Source page exceeds the result or byte limit".into());
        }
        let raw = page.results.len();
        let report = SourceReport {
            source_id: session.source.descriptor().id.clone(),
            status: SourceStatus::Completed,
            elapsed_ms: started.elapsed().as_millis() as u64,
            result_count: page.results.len(),
            limited: page.has_more,
            error: None,
            queried_category: None,
            failure_kind: None,
            search_route: page.search_route,
        };
        let found = crate::engine::report_from_outcomes(
            q.search.clone(),
            vec![SourceOutcome {
                report,
                results: page.results,
            }],
        );
        let mut analyzed = serde_json::to_value(
            analyze_report(found, q.analysis.clone()).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        if let Some(rows) = analyzed["results"].as_array_mut() {
            rows.retain(|row| page_identity(row).is_some_and(|id| !state.seen.contains(&id)));
        }
        enrich_search(&mut analyzed, q.cache, cancel.clone()).await;
        if cancel.is_cancelled() {
            return Err("Page cancelled; retry the same cursor".into());
        }
        let mut additions = HashSet::new();
        if let Some(rows) = analyzed["results"].as_array_mut() {
            rows.retain(|row| page_identity(row).is_some_and(|id| additions.insert(id)));
        }
        let new_bytes: usize = additions.iter().map(String::len).sum();
        if state.seen.len() + additions.len() > 10_000 || state.seen_bytes + new_bytes > 1024 * 1024
        {
            return Err("Retention limit reached; narrow the query".into());
        }
        let has_more = page.has_more && requested < 1000;
        let output = json!({"state":"completed","source_id":session.source.descriptor().id,"page":requested,
            "raw_count":raw,"unique_count":additions.len(),"has_more":has_more,
            "next_cursor":has_more.then(||format!("{id}:{}",requested+1)),
            "retry_cursor":format!("{id}:{requested}"),"coverage":"one_source_page",
            "result":crate::mcp::compact_search(&analyzed,200)});
        if serde_json::to_vec(&output)
            .map_err(|e| e.to_string())?
            .len()
            > 2 * 1024 * 1024
        {
            return Err("Page response exceeds retention limit; narrow the query".into());
        }
        state.seen_bytes += new_bytes;
        state.seen.extend(additions);
        state.page += 1;
        state.last = Some(output.clone());
        Ok(output)
    }
}
