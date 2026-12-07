//! Agent-controlled searches whose completed sources can be read before the slowest one.
use crate::{
    SearchEngine, SearchRequest, SearchSource, SourceOutcome,
    agent::{AgentLimits, AgentRequest},
    analysis::{AnalysisRequest, analyze_report},
    torbox_cache::{CacheMode, SearchCache, enrich_search},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const MAX_ACTIVE: usize = 4;
const MAX_JOBS: usize = 8;
const RETENTION: Duration = Duration::from_secs(300);
const MAX_RETAINED_BYTES: usize = 16 * 1024 * 1024;
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    search: SearchRequest,
    analysis: AnalysisRequest,
    #[serde(default)]
    limits: AgentLimits,
    #[serde(default = "default_max_results")]
    max_results: usize,
    cache: Option<SearchCache>,
}
fn default_max_results() -> usize {
    20
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobId {
    job_id: String,
}

struct State {
    outcomes: Vec<SourceOutcome>,
    bytes: usize,
    revision: u64,
    finished: Option<Instant>,
    error: Option<String>,
    final_result: Option<Value>,
}
struct Job {
    search: SearchRequest,
    analysis: AnalysisRequest,
    max_results: usize,
    cache: Option<SearchCache>,
    sources: Vec<String>,
    started: Instant,
    cancel: CancellationToken,
    state: Mutex<State>,
    updated: tokio::sync::Notify,
    task: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Default)]
pub(crate) struct Searches {
    jobs: Mutex<HashMap<String, Arc<Job>>>,
}

pub(crate) fn failure(message: impl ToString) -> Value {
    json!({"schema_version":1,"state":"failed","error":message.to_string()})
}

impl Searches {
    pub(crate) fn start(
        &self,
        args: Value,
        sources: Vec<Arc<dyn SearchSource>>,
        shutdown: &CancellationToken,
    ) -> Value {
        let input: Start = match serde_json::from_value(args) {
            Ok(v) => v,
            Err(e) => return failure(e),
        };
        if !(1..=200).contains(&input.max_results) {
            return failure("max_results must be 1..200");
        }
        let request = AgentRequest::Search {
            schema_version: 1,
            search: input.search.clone(),
            analysis: input.analysis.clone(),
            limits: input.limits.clone(),
        };
        if let Err(e) = request.validate() {
            return failure(e);
        }
        let engine = match SearchEngine::new(sources, input.limits.search_limits()) {
            Ok(v) => v,
            Err(e) => return failure(e),
        };
        let selected = match engine.selected_source_ids(&input.search) {
            Ok(v) => v,
            Err(e) => return failure(e),
        };
        let mut jobs = self.jobs.lock().unwrap();
        jobs.retain(|_, job| {
            job.state
                .lock()
                .unwrap()
                .finished
                .is_none_or(|at| at.elapsed() < RETENTION)
        });
        if jobs
            .values()
            .filter(|job| job.state.lock().unwrap().finished.is_none())
            .count()
            >= MAX_ACTIVE
        {
            return failure("Search capacity reached; cancel or finish an active search");
        }
        while jobs.len() >= MAX_JOBS {
            let oldest = jobs
                .iter()
                .filter_map(|(id, job)| {
                    job.state
                        .lock()
                        .unwrap()
                        .finished
                        .map(|at| (id.clone(), at))
                })
                .min_by_key(|(_, at)| *at)
                .unwrap()
                .0;
            jobs.remove(&oldest);
        }
        let id = format!(
            "s{:x}-{:x}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        );
        let job = Arc::new(Job {
            search: input.search,
            analysis: input.analysis,
            max_results: input.max_results,
            cache: input.cache,
            sources: selected,
            started: Instant::now(),
            cancel: shutdown.child_token(),
            state: Mutex::new(State {
                outcomes: vec![],
                bytes: 0,
                revision: 0,
                finished: None,
                error: None,
                final_result: None,
            }),
            updated: tokio::sync::Notify::new(),
            task: Mutex::new(None),
        });
        jobs.insert(id.clone(), job.clone());
        let running = job.clone();
        let cache = input.cache;
        let task = tokio::spawn(async move {
            engine
                .for_each_outcome(
                    &running.search,
                    &running.sources,
                    running.cancel.clone(),
                    |mut outcome| {
                        let bytes = serde_json::to_vec(&outcome.results)
                            .map_or(MAX_RETAINED_BYTES + 1, |v| v.len());
                        let mut state = running.state.lock().unwrap();
                        if state.bytes.saturating_add(bytes) > MAX_RETAINED_BYTES {
                            outcome.results.clear();
                            outcome.report.limited = true;
                            state.error = Some(
                                "Search retention limit reached; results are incomplete".into(),
                            );
                            running.cancel.cancel();
                        } else {
                            state.bytes += bytes;
                        }
                        state.outcomes.push(outcome);
                        state.revision += 1;
                        drop(state);
                        running.updated.notify_waiters();
                    },
                )
                .await;
            let (outcomes, limited) = {
                let state = running.state.lock().unwrap();
                (state.outcomes.clone(), state.error.is_some())
            };
            let final_result =
                match analyzed_search(&running, outcomes, limited || running.cancel.is_cancelled())
                {
                    Ok(mut report) => {
                        enrich_search(&mut report, cache, running.cancel.clone()).await;
                        if running.cancel.is_cancelled() {
                            report["partial"] = json!(true);
                        }
                        Ok(crate::mcp::compact_search(&report, running.max_results))
                    }
                    Err(error) => Err(error.to_string()),
                };
            let mut state = running.state.lock().unwrap();
            match final_result {
                Ok(report) => state.final_result = Some(report),
                Err(error) => state.error = Some(error),
            }
            state.finished = Some(Instant::now());
            state.revision += 1;
            drop(state);
            running.updated.notify_waiters();
        });
        *job.task.lock().unwrap() = Some(task);
        drop(jobs);
        self.snapshot(&id, &job, None)
    }

    pub(crate) fn status(&self, args: Value, cancel: bool) -> Value {
        let input: JobId = match serde_json::from_value(args) {
            Ok(v) => v,
            Err(e) => return failure(e),
        };
        let job = match self.live_job(&input.job_id) {
            Ok(job) => job,
            Err(error) => return failure(error),
        };
        if cancel {
            let mut state = job.state.lock().unwrap();
            if state.finished.is_none() && !job.cancel.is_cancelled() {
                job.cancel.cancel();
                state.revision += 1;
                drop(state);
                job.updated.notify_waiters();
            }
        }
        self.snapshot(&input.job_id, &job, None)
    }

    fn live_job(&self, id: &str) -> Result<Arc<Job>, &'static str> {
        let job = self.jobs.lock().unwrap().get(id).cloned().ok_or(
            "Unknown search job; expired or server restarted. No search was repeated.",
        )?;
        if job
            .state
            .lock()
            .unwrap()
            .finished
            .is_some_and(|at| at.elapsed() >= RETENTION)
        {
            return Err("Search job expired; no search was repeated");
        }
        Ok(job)
    }

    pub(crate) async fn status_wait(&self, mut args: Value, cancel: CancellationToken) -> Value {
        let Some(fields) = args.as_object_mut() else { return failure("Expected an object"); };
        let wait_ms = match fields.remove("wait_ms") {
            None => 0,
            Some(value) => match value.as_u64() {
                Some(ms @ 0..=20_000) => ms,
                _ => return failure("wait_ms must be 0..20000"),
            },
        };
        let after_revision = match fields.remove("after_revision") {
            None => None,
            Some(value) => match value.as_u64() {
                Some(revision) => Some(revision),
                None => return failure("after_revision must be a nonnegative revision from this job"),
            },
        };
        let input: JobId = match serde_json::from_value(args) {
            Ok(input) => input,
            Err(error) => return failure(error),
        };
        let job = match self.live_job(&input.job_id) {
            Ok(job) => job,
            Err(error) => return failure(error),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
        loop {
            // Register before inspecting state so an event cannot be missed.
            let updated = job.updated.notified();
            {
                let state = job.state.lock().unwrap();
                if after_revision.is_some_and(|revision| revision > state.revision) {
                    return failure("after_revision is newer than this search");
                }
                if wait_ms == 0 || state.finished.is_some()
                    || after_revision.is_some_and(|revision| revision < state.revision)
                {
                    break;
                }
            }
            tokio::select! {
                _ = updated => {},
                _ = tokio::time::sleep_until(deadline) => break,
                _ = cancel.cancelled() => {
                    let mut result = failure("Status wait cancelled; search keeps running");
                    result["job_id"] = json!(input.job_id);
                    return result;
                },
            }
        }
        self.snapshot(&input.job_id, &job, after_revision)
    }

    fn snapshot(&self, id: &str, job: &Job, after_revision: Option<u64>) -> Value {
        let state = job.state.lock().unwrap();
        let pending: Vec<_> = job
            .sources
            .iter()
            .filter(|id| !state.outcomes.iter().any(|o| &o.report.source_id == *id))
            .cloned()
            .collect();
        let done = state.finished.is_some();
        let status = if state.error.is_some() {
            "failed"
        } else if job.cancel.is_cancelled() {
            if done { "cancelled" } else { "cancelling" }
        } else if done {
            "completed"
        } else {
            "running"
        };
        let elapsed = state
            .finished
            .unwrap_or_else(Instant::now)
            .duration_since(job.started)
            .as_millis();
        let incomplete = !done || state.error.is_some() || job.cancel.is_cancelled();
        let revision = state.revision;
        let unchanged = !done && after_revision == Some(revision);
        let error = state.error.clone();
        let final_result = state.final_result.clone();
        let outcomes = if !unchanged && final_result.is_none() {
            state.outcomes.clone()
        } else {
            vec![]
        };
        drop(state);
        let result = match (unchanged, final_result) {
            (true, _) => Value::Null,
            (_, Some(report)) => report,
            (_, None) => match analyzed_search(job, outcomes, incomplete) {
                Ok(mut report) => {
                    if job.cache.is_some_and(|cache| cache.mode == CacheMode::Only) {
                        report["results"] = json!([]);
                        report["cache"] = json!({"service":"torbox","mode":"only","state":if done {"unavailable"} else {"pending"}});
                    }
                    crate::mcp::compact_search(&report, job.max_results)
                }
                Err(error) => return failure(error),
            },
        };
        let mut response = json!({"schema_version":1,"job_id":id,"state":status,"done":done,"revision":revision,
            "elapsed_ms":elapsed,"selected_sources":job.sources,"pending_sources":pending,"error":error,"result":result,
            "selection_owner":"agent","expires_after_completion_seconds":RETENTION.as_secs()});
        if unchanged {
            response.as_object_mut().unwrap().remove("result");
            response["unchanged"] = json!(true);
        }
        response
    }

    pub(crate) async fn shutdown(&self) {
        let jobs: Vec<_> = self
            .jobs
            .lock()
            .unwrap()
            .drain()
            .map(|(_, job)| job)
            .collect();
        for job in &jobs {
            job.cancel.cancel();
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        for job in jobs {
            let task = job.task.lock().unwrap().take();
            if let Some(mut task) = task {
                if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                    task.abort();
                    let _ = task.await;
                }
            }
        }
    }
}

fn analyzed_search(
    job: &Job,
    outcomes: Vec<SourceOutcome>,
    incomplete: bool,
) -> Result<Value, crate::SearchError> {
    let mut report = crate::engine::report_from_outcomes(job.search.clone(), outcomes);
    report.partial |= incomplete;
    analyze_report(report, job.analysis.clone())
        .and_then(|report| serde_json::to_value(report).map_err(Into::into))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        SearchError, SearchLimits, SearchResult, SourceDescriptor, SourceStatus, TorrentReference,
    };
    use async_trait::async_trait;
    use tokio::sync::Semaphore;

    struct Source {
        descriptor: SourceDescriptor,
        gate: Arc<Semaphore>,
    }
    #[async_trait]
    impl SearchSource for Source {
        fn descriptor(&self) -> &SourceDescriptor {
            &self.descriptor
        }
        async fn search(
            &self,
            _: &SearchRequest,
            _: &SearchLimits,
            _: CancellationToken,
        ) -> SourceOutcome {
            let _permit = self.gate.acquire().await.unwrap();
            let mut output =
                crate::engine::empty_outcome(&self.descriptor.id, SourceStatus::Completed, None);
            output.results = ["Work 720p WEB-DL", "Work 2160p BluRay REMUX"]
                .into_iter()
                .enumerate()
                .map(|(n, title)| SearchResult {
                    title: title.into(),
                    reference: TorrentReference::Magnet {
                        uri: format!("magnet:?xt=urn:btih:{n:040x}"),
                        info_hash_v1: Some(format!("{n:040x}")),
                    },
                    observations: vec![],
                })
                .collect();
            output.report.result_count = output.results.len();
            output
        }
        async fn resolve(
            &self,
            _: &str,
            _: &SearchLimits,
            _: CancellationToken,
        ) -> Result<TorrentReference, SearchError> {
            unreachable!()
        }
    }
    fn source(id: &str, gate: Arc<Semaphore>) -> Arc<dyn SearchSource> {
        Arc::new(Source {descriptor:serde_json::from_value(json!({"id":id,"name":id,"site_url":"https://example.org","categories":["all"],"resolves_http":false})).unwrap(),gate})
    }
    fn args() -> Value {
        // This fixture exercises source scheduling and ranking without reading a real TorBox profile.
        json!({"search":{"query":"Work","sources":["fast","slow"]},"analysis":{"target":{"title":"Work"},"filters":{"resolutions":[2160],"formats":["remux"]}},"cache":{"service":"torbox","mode":"off"},"max_results":1})
    }
    async fn wait(searches: &Searches, id: &Value, complete: bool) -> Value {
        for _ in 0..200 {
            let value = searches.status(json!({"job_id":id}), false);
            if (complete && value["done"] == true)
                || (!complete && value["revision"].as_u64().unwrap() > 0)
            {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("search failed to make progress");
    }
    #[tokio::test]
    async fn first_results_precede_slow_source_and_final_matches_blocking() {
        let searches = Searches::default();
        let slow = Arc::new(Semaphore::new(0));
        let sources = vec![
            source("fast", Arc::new(Semaphore::new(1))),
            source("slow", slow.clone()),
        ];
        let started = searches.start(args(), sources.clone(), &CancellationToken::new());
        let id = &started["job_id"];
        let first = wait(&searches, id, false).await;
        assert_eq!(first["state"], "running");
        assert_eq!(first["pending_sources"], json!(["slow"]));
        assert_eq!(first["result"]["partial"], true);
        assert_eq!(first["result"]["results"].as_array().unwrap().len(), 1);
        assert!(
            first["result"]["results"][0]["title"]
                .as_str()
                .unwrap()
                .contains("2160p")
        );
        slow.add_permits(1);
        let final_ = wait(&searches, id, true).await;
        assert_eq!(final_["state"], "completed");
        assert_eq!(final_["result"]["partial"], false);
        let input: Start = serde_json::from_value(args()).unwrap();
        let blocking = SearchEngine::new(sources, input.limits.search_limits())
            .unwrap()
            .search(input.search, CancellationToken::new())
            .await
            .unwrap();
        let expected =
            serde_json::to_value(analyze_report(blocking, input.analysis).unwrap()).unwrap();
        assert_eq!(final_["result"], crate::mcp::compact_search(&expected, 1));
        searches.shutdown().await;
    }

    #[tokio::test]
    async fn revision_wait_returns_only_new_progress_and_always_delivers_final_evidence() {
        let searches = Searches::default();
        let fast = Arc::new(Semaphore::new(0));
        let slow = Arc::new(Semaphore::new(0));
        let started = searches.start(
            args(), vec![source("fast", fast.clone()), source("slow", slow.clone())],
            &CancellationToken::new(),
        );
        let id = &started["job_id"];
        let for_update = json!({"job_id":id,"after_revision":started["revision"],"wait_ms":1_000});
        let (first, second, ()) = tokio::join!(
            searches.status_wait(for_update.clone(), CancellationToken::new()),
            searches.status_wait(for_update, CancellationToken::new()),
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                fast.add_permits(1);
            },
        );
        assert!(!first["done"].as_bool().unwrap());
        assert_eq!(first["pending_sources"], json!(["slow"]));
        assert_eq!(first["revision"], second["revision"]);
        assert_eq!(first["result"], second["result"]);
        assert_eq!(first["result"]["results"].as_array().unwrap().len(), 1);
        let unchanged = searches.status_wait(
            json!({"job_id":id,"after_revision":first["revision"],"wait_ms":20}),
            CancellationToken::new(),
        ).await;
        assert_eq!(unchanged["unchanged"], true);
        assert_eq!(unchanged["revision"], first["revision"]);
        assert!(unchanged.get("result").is_none());
        println!("repeated_progress_json_bytes={} unchanged_json_bytes={}",
            first.to_string().len(), unchanged.to_string().len());
        slow.add_permits(1);
        let done = searches.status_wait(
            json!({"job_id":id,"wait_ms":1_000}), CancellationToken::new(),
        ).await;
        assert_eq!(done["done"], true);
        let final_again = searches.status_wait(
            json!({"job_id":id,"after_revision":done["revision"]}), CancellationToken::new(),
        ).await;
        assert_eq!(done["result"], final_again["result"]);
        searches.shutdown().await;
    }

    #[tokio::test]
    async fn cancel_preserves_completed_results_and_shutdown_drops_stalled_sources() {
        let searches = Searches::default();
        let sources = vec![
            source("fast", Arc::new(Semaphore::new(1))),
            source("slow", Arc::new(Semaphore::new(0))),
        ];
        let started = searches.start(args(), sources.clone(), &CancellationToken::new());
        let id = &started["job_id"];
        wait(&searches, id, false).await;
        searches.status(json!({"job_id":id}), true);
        let final_ = wait(&searches, id, true).await;
        assert_eq!(final_["state"], "cancelled");
        assert_eq!(final_["result"]["results"].as_array().unwrap().len(), 1);
        assert_eq!(final_["result"]["partial"], true);
        assert!(final_["pending_sources"].as_array().unwrap().is_empty());
        assert_eq!(searches.start(json!({"search":{"query":"Work","sources":["missing"]},"analysis":{"target":{"title":"Work"}}}),sources.clone(),&CancellationToken::new())["state"],"failed");
        for _ in 0..MAX_ACTIVE {
            assert!(
                searches.start(args(), sources.clone(), &CancellationToken::new())["job_id"]
                    .is_string()
            );
        }
        assert_eq!(
            searches.start(args(), sources, &CancellationToken::new())["state"],
            "failed"
        );
        tokio::time::timeout(Duration::from_secs(2), searches.shutdown())
            .await
            .unwrap();
        assert_eq!(
            searches.status(json!({"job_id":id}), false)["state"],
            "failed"
        );
    }
}
