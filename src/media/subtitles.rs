//! Bounded subtitle discovery, indexed text extraction and reference sampling.
mod affine;
pub(crate) mod document;
mod local_text;
mod extract;
mod indexed_text;
mod matching;
mod matroska;
mod pgs;
mod shift;
mod sync_engines;
mod synchronization;
mod text;
mod tracks;
pub use extract::{SubtitleExtractRequest, extract_schema, extract_subtitle};
pub use tracks::{SubtitleTracksRequest, list_tracks, tracks_schema};
pub(crate) use affine::try_sync as try_native_sync;
pub(crate) use local_text::execute as execute_local_text;
pub(crate) use local_text::diagnose as diagnose_encoding;
pub(crate) use shift::execute as execute_shift;
pub(crate) use synchronization::execute as execute_sync;
#[cfg(windows)]
pub(crate) use synchronization::validate_watch_sync;

pub(crate) fn validate_mux_file(path: &std::path::Path) -> Result<(), String> {
    let format = document::extension(path).ok_or("Choose a supported text subtitle")?;
    let (text, _) = document::read(path)?;
    document::ordered_cues(&text, format).map(|_| ())
}

use super::{MediaInput, MediaInspectionLimits, MediaInspectionRequest, gateway::ReadGateway};
use crate::{
    SearchError,
    torrent::{
        RqbitService, TorrentCatalog, TorrentPool, TorrentRuntime, TorrentService,
        TorrentServiceLimits,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock, Weak, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, process::Command};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SubtitleSource {
    Media {
        input: MediaInput,
    },
    TorrentFile {
        reference: crate::TorrentReference,
        file_id: usize,
    },
    Torrent {
        torrent: TorrentCatalog,
        file_id: usize,
    },
}

impl SubtitleSource {
    async fn catalog_selection(
        &self,
        service: &dyn TorrentService,
    ) -> Result<(TorrentCatalog, usize), SearchError> {
        let (torrent, id) = match self {
            Self::Torrent { torrent, file_id } => {
                crate::torrent::verify_catalog(service, torrent, &[*file_id])
                    .await
                    .map_err(|e| SearchError::Runtime(e.code.into()))?;
                (torrent.clone(), *file_id)
            }
            Self::TorrentFile { reference, file_id } => {
                let mut reference = reference.clone();
                crate::torrent::complete_reference(&mut reference);
                let metadata = service
                    .metadata(&reference)
                    .await
                    .map_err(|e| SearchError::Runtime(e.code.into()))?;
                (
                    crate::torrent::catalog(reference.clone(), reference, metadata)
                        .map_err(|e| SearchError::Runtime(e.code.into()))?,
                    *file_id,
                )
            }
            _ => unreachable!("Media sources do not use torrent catalogs"),
        };
        if torrent.selected_file(id)?.media_kind != "video" {
            return Err(SearchError::InvalidRequest(
                "Select an exact video file_id".into(),
            ));
        }
        Ok((torrent, id))
    }

    fn identity(&self) -> Value {
        match self {
            Self::TorrentFile { reference, file_id } => {
                let mut reference = reference.clone();
                crate::torrent::complete_reference(&mut reference);
                match reference {
                    crate::TorrentReference::Magnet { info_hash_v1, .. } => {
                        json!({"info_hash_v1":info_hash_v1,"file_id":file_id})
                    }
                    _ => json!({"kind":"caller_selected_torrent","file_id":file_id}),
                }
            }
            Self::Torrent { torrent, file_id } => {
                json!({"info_hash_v1":torrent.info_hash_v1,"file_id":file_id})
            }
            Self::Media {
                input: MediaInput::LocalFile { path },
            } => json!({"local_path":path}),
            _ => json!({"kind":"caller_selected_media"}),
        }
    }
    fn validate(&self, limits: &SubtitleSamplingLimits) -> Result<(), SearchError> {
        match self {
            Self::TorrentFile { reference, file_id } => {
                crate::torrent::validate_reference(reference)?;
                if *file_id > 10000 {
                    return Err(SearchError::InvalidRequest(
                        "file_id must be 0..10000".into(),
                    ));
                }
                Ok(())
            }
            Self::Media { input } => MediaInspectionRequest {
                input: input.clone(),
                limits: MediaInspectionLimits {
                    timeout_seconds: limits.timeout_seconds,
                    max_read_bytes: limits.max_read_bytes,
                },
                selection: Default::default(),
            }
            .validate(),
            Self::Torrent { torrent, file_id } => {
                torrent.validate()?;
                if torrent.selected_file(*file_id)?.media_kind != "video" {
                    return Err(SearchError::InvalidRequest(
                        "Select the exact video file".into(),
                    ));
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SubtitleCandidate {
    pub id: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SubtitleSamplingLimits {
    pub timeout_seconds: u64,
    pub max_read_bytes: u64,
}
impl Default for SubtitleSamplingLimits {
    fn default() -> Self {
        Self {
            timeout_seconds: 12,
            max_read_bytes: 8 * 1024 * 1024,
        }
    }
}
fn window_seconds() -> u64 {
    30
}
fn max_offset() -> f64 {
    30.0
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SubtitleComparisonRequest {
    pub source: SubtitleSource,
    /// Exact global ffprobe index, never silently take the first or a signs-only track.
    pub stream_index: Option<u64>,
    pub tagged_language: Option<String>,
    pub candidates: Vec<SubtitleCandidate>,
    #[serde(default)]
    pub limits: SubtitleSamplingLimits,
    #[serde(default = "window_seconds")]
    pub window_seconds: u64,
    #[serde(default = "max_offset")]
    pub max_offset_seconds: f64,
    #[serde(default)]
    pub refresh_reference: bool,
}
impl SubtitleComparisonRequest {
    pub fn validate(&self) -> Result<(), SearchError> {
        let invalid = |s: &str| SearchError::InvalidRequest(s.into());
        MediaInspectionRequest {
            input: MediaInput::LocalFile {
                path: "validation".into(),
            },
            limits: MediaInspectionLimits {
                timeout_seconds: self.limits.timeout_seconds,
                max_read_bytes: self.limits.max_read_bytes,
            },
            selection: Default::default(),
        }
        .validate()?;
        match (self.stream_index, self.tagged_language.as_deref()) {
            (Some(index), None) if index <= 10000 => {}
            (None, Some(language)) if language.len() == 2
                && language.bytes().all(|byte| byte.is_ascii_lowercase()) => {}
            _ => return Err(invalid("Choose exactly one stream_index or two-letter tagged_language")),
        }
        if !(10..=60).contains(&self.window_seconds)
            || !self.max_offset_seconds.is_finite()
            || !(1.0..=120.0).contains(&self.max_offset_seconds)
            || self.candidates.is_empty()
            || self.candidates.len() > 8
        {
            return Err(invalid(
                "Choose an embedded stream, 1..8 local subtitle candidates, window_seconds 10..60 and max_offset_seconds 1..120",
            ));
        }
        let mut ids = std::collections::HashSet::new();
        if self.candidates.iter().any(|c| {
            c.id.is_empty()
                || c.id.len() > 128
                || !ids.insert(&c.id)
                || c.path.as_os_str().is_empty()
        }) {
            return Err(invalid(
                "Candidate IDs must be unique nonempty strings (<=128 characters) with explicit local paths",
            ));
        }
        self.source.validate(&self.limits)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(super) struct Cue {
    pub start: f64,
    pub end: f64,
}
#[derive(Debug, Clone, Serialize)]
pub(super) struct Window {
    pub start: f64,
    pub end: f64,
}
#[derive(Clone, Serialize)]
pub(super) struct SubtitleReferenceSamples {
    pub evidence_source: &'static str,
    pub stream_index: u64,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub duration_seconds: f64,
    pub windows: Vec<Window>,
    pub(super) cues: Vec<Cue>,
}
type Cache = HashMap<String, (Instant, Arc<SubtitleReferenceSamples>)>;
fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

type ReferenceLock = tokio::sync::Mutex<()>;
fn reference_lock(key: &str) -> Arc<ReferenceLock> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Weak<ReferenceLock>>>> = OnceLock::new();
    let mut locks = LOCKS.get_or_init(Default::default).lock().unwrap();
    locks.retain(|_, lock| lock.strong_count() != 0);
    if let Some(lock) = locks.get(key).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(ReferenceLock::new(()));
    locks.insert(key.into(), Arc::downgrade(&lock));
    lock
}

fn cached_reference(key: &str) -> Option<Arc<SubtitleReferenceSamples>> {
    let mut cache = cache().lock().unwrap();
    cache.retain(|_, (when, _)| when.elapsed() < Duration::from_secs(300));
    cache.get(key).map(|(_, samples)| samples.clone())
}

async fn cache_key(request: &SubtitleComparisonRequest) -> Result<String, SearchError> {
    let mut digest = Sha256::new();
    digest.update(serde_json::to_vec(&request.source)?);
    digest.update(serde_json::to_vec(&(request.stream_index, &request.tagged_language))?);
    digest.update(request.window_seconds.to_le_bytes());
    if let SubtitleSource::Media {
        input: MediaInput::LocalFile { path },
    } = &request.source
    {
        let path = tokio::fs::canonicalize(path).await?;
        let metadata = tokio::fs::metadata(&path).await?;
        digest.update(path.to_string_lossy().as_bytes());
        digest.update(metadata.len().to_le_bytes());
        digest.update(format!("{:?}", metadata.modified()?).as_bytes());
    }
    Ok(format!("{:x}", digest.finalize()))
}

type ParsedCandidate = (String, PathBuf, Result<Vec<Cue>, String>);

pub(crate) struct ParsedCandidates(Vec<ParsedCandidate>);

impl ParsedCandidates {
    pub(crate) fn unreadable_result(&self) -> Option<Value> {
        self.0.iter().all(|(_, _, cues)| cues.is_err()).then(|| {
            json!({"state":"failed","reason":"no_readable_candidates",
                "candidates":self.0.iter().map(|(id,path,cues)|json!({
                    "id":id,"path":path,"verdict":"uncertain","reason":cues.as_ref().err()
                })).collect::<Vec<_>>()})
        })
    }
}

pub(crate) async fn parse_candidates(
    request: &SubtitleComparisonRequest,
) -> Result<ParsedCandidates, SearchError> {
    let candidates = request.candidates.clone();
    tokio::task::spawn_blocking(move || {
        candidates
            .into_iter()
            .map(|c| {
                let cues = text::read(&c.path);
                (c.id, c.path, cues)
            })
            .collect::<Vec<_>>()
    })
    .await
    .map(ParsedCandidates)
    .map_err(|_| SearchError::Runtime("Subtitle parsing failed".into()))
}

fn score_candidates(
    candidates: &[ParsedCandidate],
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
    mut score: impl FnMut(&[Cue]) -> Value,
) -> Vec<Value> {
    // Different files and dialogue can have exactly the same timing. Only
    // share the timing calculation, and keep one result for every candidate.
    let mut scored = Vec::<(&[Cue], Value)>::new();
    candidates
        .iter()
        .map(|(id, path, cues)| {
            if cancel.is_cancelled() || tokio::time::Instant::now() >= deadline {
                return json!({"id":id,"path":path,"verdict":"uncertain","reason":"comparison_deadline"});
            }
            let cues = match cues {
                Ok(cues) => cues,
                Err(error) => return json!({"id":id,"path":path,"verdict":"uncertain","reason":error}),
            };
            let mut result = if let Some((_, prior)) = scored.iter().find(|(other, _)| *other == cues.as_slice()) {
                prior.clone()
            } else {
                let value = score(cues);
                if value["reason"] != "comparison_deadline" {
                    scored.push((cues, value.clone()));
                }
                value
            };
            result["id"] = json!(id);
            result["path"] = json!(path);
            result
        })
        .collect()
}

pub async fn compare(
    request: SubtitleComparisonRequest,
    ffprobe: &Path,
    runtime: &TorrentRuntime,
    pool: Option<&TorrentPool>,
    cancel: CancellationToken,
) -> Result<Value, SearchError> {
    request.validate()?;
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(request.limits.timeout_seconds);
    let candidates = parse_candidates(&request).await?;
    if let Some(result) = candidates.unreadable_result() {
        return Ok(result);
    }
    compare_parsed(request, candidates, ffprobe, runtime, pool, cancel, deadline).await
}

pub(crate) async fn compare_parsed(
    request: SubtitleComparisonRequest,
    candidates: ParsedCandidates,
    ffprobe: &Path,
    runtime: &TorrentRuntime,
    pool: Option<&TorrentPool>,
    cancel: CancellationToken,
    deadline: tokio::time::Instant,
) -> Result<Value, SearchError> {
    let started = deadline - Duration::from_secs(request.limits.timeout_seconds);
    let parsed = candidates.0;
    let key = cache_key(&request).await?;
    let mut cached = if request.refresh_reference { None } else { cached_reference(&key) };
    let reference_guard = if !request.refresh_reference && cached.is_none() {
        let lock = reference_lock(&key);
        let lock = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err("cancelled"),
            result = tokio::time::timeout_at(deadline, lock.lock_owned()) =>
                result.map_err(|_| "reference_timeout"),
        };
        match lock {
            Ok(guard) => {
                cached = cached_reference(&key);
                Some(guard)
            }
            Err(reason) => return Ok(json!({
                "state":if cancel.is_cancelled() {"cancelled"} else {"partial"},
                "reason":reason,"read_bytes_charged":0,"read_requests":0,
                "elapsed_ms":started.elapsed().as_millis(),
                "candidates":parsed.iter().map(|(id,path,_)|json!({
                    "id":id,"path":path,"verdict":"uncertain","reason":"reference_not_available"
                })).collect::<Vec<_>>()
            })),
        }
    } else {
        None
    };
    let mut bytes = 0;
    let mut requests = 0;
    let cache_hit = cached.is_some();
    let samples = if let Some(samples) = cached {
        samples
    } else {
        let mut service = None;
        let mut opened = None;
        let mut read_state = None;
        let reading = async {
            let input = match &request.source {
                SubtitleSource::Media { input } => input.clone(),
                SubtitleSource::Torrent { .. } | SubtitleSource::TorrentFile { .. } => {
                    let runtime_limits = TorrentServiceLimits {
                        timeout_seconds: request.limits.timeout_seconds,
                    };
                    let active = match pool {
                        Some(pool) => pool.acquire(&cancel).await,
                        None => RqbitService::start(runtime, &runtime_limits, &cancel)
                            .await
                            .map(Arc::new),
                    }
                    .map_err(|e| SearchError::Runtime(e.code.into()))?;
                    service = Some(active.clone());
                    let (torrent, file_id) =
                        request.source.catalog_selection(active.as_ref()).await?;
                    let file = torrent.selected_file(file_id)?;
                    let input = active
                        .open_file_on_demand(&torrent, file)
                        .await
                        .map_err(|e| SearchError::Runtime(e.code.into()))?;
                    opened = Some((torrent.clone(), file.clone()));
                    input
                }
            };
            let gateway = ReadGateway::start(&input, request.limits.max_read_bytes).await?;
            read_state = Some(gateway.state.clone());
            let output = sample(&request, &gateway, ffprobe, deadline, &cancel).await;
            bytes = gateway.state.bytes_read.load(Ordering::Relaxed);
            requests = gateway.state.requests.load(Ordering::Relaxed);
            let read_failure = gateway.state.failure.lock().unwrap().clone();
            gateway.stop().await;
            if let Some(code) = read_failure {
                return Err(SearchError::Runtime(code));
            }
            output
        };
        let output = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(SearchError::Runtime("cancelled".into())),
            result = tokio::time::timeout_at(deadline, reading) => {
                result.unwrap_or_else(|_| Err(SearchError::Runtime("reference_timeout".into())))
            }
        };
        if let Some(state) = read_state {
            bytes = state.bytes_read.load(Ordering::Relaxed);
            requests = state.requests.load(Ordering::Relaxed);
        }
        let mut cleanup_failed = false;
        if let Some(active) = service {
            if let Some((torrent, file)) = opened {
                cleanup_failed |= active.close_file(&torrent, &file).await.is_err();
            }
            if let Some(pool) = pool {
                pool.touch().await;
            } else {
                cleanup_failed |= active.shutdown().await.is_err();
            }
        }
        if cleanup_failed {
            return Err(SearchError::Runtime("reference_cleanup_failed".into()));
        }
        match output {
            Ok(SampleOutcome::NeedsSelection(mut value)) => {
                value["read_bytes_charged"] = json!(bytes);
                value["read_requests"] = json!(requests);
                value["elapsed_ms"] = json!(started.elapsed().as_millis());
                return Ok(value);
            }
            Ok(SampleOutcome::Samples(samples)) => {
                let samples = Arc::new(samples);
                let mut cache = cache().lock().unwrap();
                if cache.len() >= 16 {
                    if let Some(oldest) = cache
                        .iter()
                        .min_by_key(|(_, (when, _))| *when)
                        .map(|(key, _)| key.clone())
                    {
                        cache.remove(&oldest);
                    }
                }
                cache.insert(key, (Instant::now(), samples.clone()));
                samples
            }
            Err(error) => {
                return Ok(
                    json!({"state":if cancel.is_cancelled(){"cancelled"}else{"partial"},"reason":safe_reason(error),"read_bytes_charged":bytes,"read_requests":requests,"elapsed_ms":started.elapsed().as_millis(),
                "candidates":parsed.iter().map(|(id,path,_)|json!({"id":id,"path":path,"verdict":"uncertain","reason":"reference_not_available"})).collect::<Vec<_>>()}),
                );
            }
        }
    };
    // Matching each candidate is independent once the bounded reference samples exist.
    drop(reference_guard);
    let reference = samples.clone();
    let offset = request.max_offset_seconds;
    let signal = cancel.clone();
    let work = tokio::task::spawn_blocking(move || {
        score_candidates(&parsed, &signal, deadline, |cues| {
            matching::compare(&reference, cues, offset, &signal, deadline)
        })
    }).await.map_err(|_| SearchError::Runtime("Subtitle matching failed".into()))?;
    Ok(
        json!({"state":if cancel.is_cancelled(){"cancelled"}else if work.iter().any(|r|r["verdict"]=="uncertain"){"partial"}else{"completed"},
        "reference":{"stream_index":samples.stream_index,"codec":samples.codec,"language":samples.language,"title":samples.title,"duration_seconds":samples.duration_seconds,
            "windows":samples.windows,"sampled_cues":samples.cues.len(),"cache_hit":cache_hit,"cache_ttl_seconds":300,"evidence_source":samples.evidence_source},
        "read_bytes_charged":bytes,"read_requests":requests,"read_budget_bytes":request.limits.max_read_bytes,"elapsed_ms":started.elapsed().as_millis(),"candidates":work,
        "source_identity":request.source.identity(),"scope":"sampled_timing_only","score_basis":"sampled_timing_heuristic_not_percentage_verified","changes_applied":false,
        "limitations":["Timing similarity does not verify translation text, language or every line","Reference must be the chosen full-dialogue track; tags are claims","No whole-video or audio fallback; insufficient/ambiguous samples remain uncertain","Cache reuse is source-reference based, not a complete media content hash"]}),
    )
}

fn safe_reason(error: SearchError) -> String {
    let message = error.to_string();
    for code in [
        "reference_timeout",
        "cancelled",
        "read_budget_exceeded",
        "unsupported_reference_codec",
        "reference_stream_missing",
        "reference_duration_unknown",
        "reference_probe_failed",
        "reference_output_limit",
        "reference_no_cues",
        "reference_index_invalid",
        "torrent_identity_mismatch",
        "torrent_catalog_changed",
        "torrent_service_timeout",
        "torrent_metadata_invalid",
        "torrent_metadata_too_large",
        "torrent_service_failed",
        "torrent_runtime_missing",
    ] {
        if message.contains(code) {
            return code.into();
        }
    }
    "reference_read_failed".into()
}

async fn probe(
    ffprobe: &Path,
    url: &str,
    extra: &[String],
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<Value, SearchError> {
    let mut command = Command::new(ffprobe);
    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    command
        .args([
            "-v",
            "error",
            "-of",
            "json",
            "-protocol_whitelist",
            "http,tcp",
            "-format_whitelist",
            "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,mpegts,avi",
            "-threads",
            "1",
            "-max_alloc",
            "67108864",
            "-probesize",
            "131072",
            "-analyzeduration",
            "0",
        ])
        .args(extra)
        .arg("-i")
        .arg(url);
    let mut child = command
        .spawn()
        .map_err(|_| SearchError::Runtime("reference_probe_failed".into()))?;
    let stdout = child.stdout.take().unwrap();
    let reading = async {
        let mut bytes = Vec::new();
        stdout
            .take(2 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > 2 * 1024 * 1024 {
            return Err(SearchError::Runtime("reference_output_limit".into()));
        }
        if !child.wait().await?.success() {
            return Err(SearchError::Runtime("reference_probe_failed".into()));
        }
        serde_json::from_slice(&bytes).map_err(SearchError::from)
    };
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(SearchError::Runtime("cancelled".into())),
        result = tokio::time::timeout_at(deadline, reading) => {
            result.unwrap_or_else(|_| Err(SearchError::Runtime("reference_timeout".into())))
        }
    };
    let _ = child.kill().await;
    let _ = child.wait().await;
    result
}

pub(super) enum SampleOutcome {
    Samples(SubtitleReferenceSamples),
    NeedsSelection(Value),
}

async fn sample(
    request: &SubtitleComparisonRequest,
    gateway: &ReadGateway,
    ffprobe: &Path,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<SampleOutcome, SearchError> {
    let stream_index = match matroska::sample(request, gateway).await? {
        Some(matroska::Sample::ProbeIndex(index)) => Some(index),
        Some(matroska::Sample::Outcome(outcome)) => return Ok(outcome),
        None => request.stream_index,
    };
    let Some(stream_index) = stream_index else {
        return Ok(SampleOutcome::NeedsSelection(json!({
            "state":"needs_selection","reason":"choose_an_explicit_subtitle_track",
            "requested_language":request.tagged_language
        })));
    };
    let metadata = probe(
        ffprobe,
        &gateway.url,
        &["-show_streams".into(), "-show_format".into()],
        deadline,
        cancel,
    )
    .await?;
    let stream = metadata["streams"]
        .as_array()
        .and_then(|s| {
            s.iter().find(|s| {
                s["index"].as_u64() == Some(stream_index) && s["codec_type"] == "subtitle"
            })
        })
        .ok_or_else(|| SearchError::Runtime("reference_stream_missing".into()))?;
    let codec = stream["codec_name"].as_str().unwrap_or("");
    if !["ass", "ssa", "subrip", "webvtt", "mov_text", "text"].contains(&codec) {
        return Err(SearchError::Runtime("unsupported_reference_codec".into()));
    }
    let duration = metadata["format"]["duration"]
        .as_str()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n >= 30.0 && *n <= 86400.0)
        .ok_or_else(|| SearchError::Runtime("reference_duration_unknown".into()))?;
    let windows = sample_windows(request, duration);
    let intervals = windows
        .iter()
        .map(|w| format!("{:.3}%{:.3}", w.start, w.end))
        .collect::<Vec<_>>()
        .join(",");
    let packets = probe(
        ffprobe,
        &gateway.url,
        &[
            "-select_streams".into(),
            stream_index.to_string(),
            "-show_packets".into(),
            "-show_entries".into(),
            "packet=stream_index,pts_time,duration_time".into(),
            "-read_intervals".into(),
            intervals,
        ],
        deadline,
        cancel,
    )
    .await?;
    let mut cues = Vec::new();
    for packet in packets["packets"].as_array().map_or(&[][..], Vec::as_slice) {
        let Some(start) = packet["pts_time"]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
        else {
            continue;
        };
        let Some(length) = packet["duration_time"]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
        else {
            continue;
        };
        if start.is_finite()
            && length.is_finite()
            && length > 0.0
            && length <= 120.0
            && windows.iter().any(|w| start >= w.start && start < w.end)
        {
            cues.push(Cue {
                start,
                end: start + length,
            });
        }
    }
    if cues.len() > 10000 {
        return Err(SearchError::Runtime("reference_output_limit".into()));
    }
    cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    cues.dedup_by(|a, b| a.start == b.start && a.end == b.end);
    if cues.is_empty() {
        return Err(SearchError::Runtime("reference_no_cues".into()));
    }
    Ok(SampleOutcome::Samples(SubtitleReferenceSamples {
        evidence_source: "ffprobe_packet_timing",
        stream_index,
        codec: codec.into(),
        language: stream["tags"]["language"].as_str().map(str::to_owned),
        title: stream["tags"]["title"].as_str().map(str::to_owned),
        duration_seconds: duration,
        windows,
        cues,
    }))
}

fn sample_windows(request: &SubtitleComparisonRequest, duration: f64) -> Vec<Window> {
    let length = (request.window_seconds as f64).min(duration / 6.0);
    [0.12, 0.48, 0.84]
        .into_iter()
        .map(|fraction| {
            let start = (duration * fraction).min(duration - length);
            Window {
                start,
                end: start + length,
            }
        })
        .collect()
}

pub fn schema() -> Value {
    let mut schema = json!({"type":"object","properties":{
    "source":{"oneOf":[{"type":"object","properties":{"kind":{"const":"media"},"input":{"type":"object","description":"MediaInput: local_file path, remote_https URL, or local download_service URL + exact size_bytes"}},"required":["kind","input"],"additionalProperties":false},{"type":"object","properties":{"kind":{"const":"torrent"},"torrent":{"type":"object","description":"Full catalog returned by torrent_files (view=full)"},"file_id":{"type":"integer","minimum":0}},"required":["kind","torrent","file_id"],"additionalProperties":false}]},
    "stream_index":{"type":"integer","minimum":0,"maximum":10000,"description":"Exact global subtitle stream index from inspection"},
    "tagged_language":{"type":"string","pattern":"^[a-z]{2}$","description":"Use one uniquely tagged Matroska dialogue track. Otherwise choose an explicit index."},
    "candidates":{"type":"array","minItems":1,"maxItems":8,"items":{"type":"object","properties":{"id":{"type":"string"},"path":{"type":"string"}},"required":["id","path"],"additionalProperties":false}},
    "limits":{"type":"object","properties":{"timeout_seconds":{"type":"integer","minimum":1,"maximum":120,"default":12},"max_read_bytes":{"type":"integer","minimum":65536,"maximum":134217728,"default":8388608}},"additionalProperties":false},
    "window_seconds":{"type":"integer","minimum":10,"maximum":60,"default":30},"max_offset_seconds":{"type":"number","minimum":1,"maximum":120,"default":30},"refresh_reference":{"type":"boolean","default":false}
},"required":["source","candidates"],"oneOf":[{"required":["stream_index"]},{"required":["tagged_language"]}],"additionalProperties":false});
    schema["properties"]["source"]["oneOf"].as_array_mut().unwrap().insert(0, json!({"type":"object","properties":{
        "kind":{"const":"torrent_file"},
        "reference":{"type":"object","properties":{"kind":{"enum":["magnet","http"]},"uri":{"type":"string"},"info_hash_v1":{"type":"string"},"source_id":{"type":"string"}},"required":["kind","uri"]},
        "file_id":{"type":"integer","minimum":0,"maximum":10000}
    },"required":["kind","reference","file_id"],"additionalProperties":false,"description":"Preferred short input: exact result reference + selected file_id. No full catalog copying."}));
    schema["properties"]["source"]["oneOf"][1]["properties"]["input"] = json!({"oneOf":[
        {"type":"object","properties":{"kind":{"const":"local_file"},"path":{"type":"string"}},"required":["kind","path"],"additionalProperties":false},
        {"type":"object","properties":{"kind":{"const":"remote_https"},"url":{"type":"string"},"size_bytes":{"type":"integer","minimum":1}},"required":["kind","url"],"additionalProperties":false},
        {"type":"object","properties":{"kind":{"const":"download_service"},"url":{"type":"string"},"size_bytes":{"type":"integer","minimum":1}},"required":["kind","url","size_bytes"],"additionalProperties":false}
    ]});
    schema
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(path: &Path) -> Value {
        json!({"source":{"kind":"media","input":{"kind":"local_file","path":path}},"stream_index":2,"candidates":[{"id":"chosen","path":"chosen.srt"}]})
    }

    #[test]
    fn short_torrent_source_has_typed_schema_and_validates_reference() {
        let value = json!({"kind":"torrent_file","reference":{"kind":"magnet","uri":format!("magnet:?xt=urn:btih:{}", "1".repeat(40))},"file_id":0});
        let source: SubtitleSource = serde_json::from_value(value.clone()).unwrap();
        source.validate(&SubtitleSamplingLimits::default()).unwrap();
        assert_eq!(source.identity()["info_hash_v1"], "1".repeat(40));
        let schema = schema();
        assert_eq!(
            schema["properties"]["source"]["oneOf"][0]["properties"]["kind"]["const"],
            "torrent_file"
        );
        let mut invalid = value;
        invalid["reference"]["uri"] = json!("not a magnet");
        let source: SubtitleSource = serde_json::from_value(invalid).unwrap();
        assert!(source.validate(&SubtitleSamplingLimits::default()).is_err());
    }

    #[test]
    fn partial_limits_keep_fast_defaults_and_invalid_fields_are_rejected() {
        let mut value = request(Path::new("episode.mkv"));
        value["limits"] = json!({"max_read_bytes":65536});
        let parsed: SubtitleComparisonRequest = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(parsed.limits.timeout_seconds, 12);
        assert_eq!(parsed.limits.max_read_bytes, 65536);
        parsed.validate().unwrap();
        value["candidates"] =
            json!([{"id":"duplicate","path":"a.srt"},{"id":"duplicate","path":"b.srt"}]);
        assert!(
            serde_json::from_value::<SubtitleComparisonRequest>(value.clone())
                .unwrap()
                .validate()
                .is_err()
        );
        value["unexpected"] = json!(true);
        assert!(serde_json::from_value::<SubtitleComparisonRequest>(value).is_err());
    }

    #[test]
    fn exact_timing_duplicates_share_scoring_and_keep_individual_results() {
        let windows: Vec<_> = [100.0, 600.0, 1100.0].into_iter()
            .map(|start| Window { start, end: start + 30.0 }).collect();
        let cues: Vec<_> = windows.iter().flat_map(|window| (0..30).map(|index| {
            let start = window.start + index as f64 * 0.91 + (index * 13 % 11) as f64 * 0.012;
            Cue { start, end: start + 0.5 + (index % 3) as f64 * 0.1 }
        })).collect();
        let reference = SubtitleReferenceSamples {
            evidence_source:"test_fixture",
            stream_index:1,
            codec:"subrip".into(),
            language:None,
            title:None,
            duration_seconds:1200.0,
            windows,
            cues:cues.clone(),
        };
        let candidates: Vec<ParsedCandidate> = (0..8).map(|index| {
            let shift = if index == 7 { 7.3 } else { 0.0 };
            (format!("chosen-{index}"), format!("mirror-{index}.srt").into(),
             Ok(cues.iter().map(|cue| Cue { start:cue.start + shift, end:cue.end + shift }).collect()))
        }).collect();
        let signal = CancellationToken::new();
        let mut measurements = Vec::new();
        let mut baseline = None;
        for combined in [false, true, true, false] {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let started = Instant::now();
            let mut calls = 0;
            let mut timing = |cues: &[Cue]| {
                calls += 1;
                matching::compare(&reference, cues, 30.0, &signal, deadline)
            };
            let results: Vec<_> = if combined {
                score_candidates(&candidates, &signal, deadline, &mut timing)
            } else {
                candidates.iter().map(|(id, path, cues)| {
                    let mut result = timing(cues.as_ref().unwrap());
                    result["id"] = json!(id);
                    result["path"] = json!(path);
                    result
                }).collect()
            };
            measurements.push((combined,calls,started.elapsed().as_micros()));
            assert_eq!(calls, if combined { 2 } else { 8 });
            assert_eq!(results[0]["verdict"], "compatible_samples");
            assert_eq!(results[7]["verdict"], "constant_offset");
            if let Some(expected) = &baseline {
                assert_eq!(&results, expected);
            }
            baseline = Some(results);
        }
        println!("duplicate_timing_scoring_calls_and_micros={measurements:?}");
    }

    #[tokio::test]
    async fn reference_key_ignores_candidates_but_tracks_local_file_and_stream_changes() {
        let folder = tempfile::tempdir().unwrap();
        let media = folder.path().join("episode.mkv");
        std::fs::write(&media, b"original").unwrap();
        let mut value: SubtitleComparisonRequest = serde_json::from_value(request(&media)).unwrap();
        let original = cache_key(&value).await.unwrap();
        value.candidates[0].path = "different.srt".into();
        assert_eq!(cache_key(&value).await.unwrap(), original);
        value.stream_index = Some(3);
        assert_ne!(cache_key(&value).await.unwrap(), original);
        value.stream_index = Some(2);
        std::fs::write(&media, b"changed file bytes").unwrap();
        assert_ne!(cache_key(&value).await.unwrap(), original);
    }
}
