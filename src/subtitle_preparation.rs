//! Optional composition of explicit subtitle downloads and one native timing comparison.
use crate::{
    SearchError,
    execution::{ExecutionBridge, provider_files},
    media::{
        MediaInput,
        subtitles::{SubtitleCandidate, SubtitleComparisonRequest, SubtitleSamplingLimits, SubtitleSource},
    },
    torrent::{TorrentPool, TorrentRuntime},
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectedSubtitle {
    id: String,
    subtitle: Value,
    #[serde(default)]
    archive_member: Option<String>,
}

fn total_timeout() -> u64 {
    60
}
fn parallel_downloads() -> usize {
    2
}
fn window() -> u64 {
    30
}
fn offset() -> f64 {
    30.0
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrepareSubtitlesRequest {
    source: Option<SubtitleSource>,
    provider_file: Option<Value>,
    stream_index: Option<u64>,
    tagged_language: Option<String>,
    candidates: Vec<SelectedSubtitle>,
    output_dir: PathBuf,
    #[serde(default)]
    repair_encoding: bool,
    #[serde(default = "total_timeout")]
    timeout_seconds: u64,
    #[serde(default = "parallel_downloads")]
    parallel: usize,
    #[serde(default)]
    limits: SubtitleSamplingLimits,
    #[serde(default = "window")]
    window_seconds: u64,
    #[serde(default = "offset")]
    max_offset_seconds: f64,
}

impl PrepareSubtitlesRequest {
    fn comparison(&self, candidates: Vec<SubtitleCandidate>) -> SubtitleComparisonRequest {
        SubtitleComparisonRequest {
            source: self.source.clone().unwrap_or_else(|| SubtitleSource::Media {
                input: MediaInput::LocalFile { path: "validation".into() },
            }),
            stream_index: self.stream_index,
            tagged_language: self.tagged_language.clone(),
            candidates,
            limits: self.limits.clone(),
            window_seconds: self.window_seconds,
            max_offset_seconds: self.max_offset_seconds,
            refresh_reference: false,
        }
    }

    fn validate(&self) -> Result<(), SearchError> {
        let invalid = |s: &str| SearchError::InvalidRequest(s.into());
        if self.source.is_some() == self.provider_file.is_some() {
            return Err(invalid("Choose exactly one source or provider_file"));
        }
        if let Some(file) = &self.provider_file {
            provider_files::validate_resolution(file).map_err(invalid)?;
        }
        if !self.output_dir.is_absolute()
            || !self.output_dir.is_dir()
            || !(1..=180).contains(&self.timeout_seconds)
            || !(1..=2).contains(&self.parallel)
            || !(1..=8).contains(&self.candidates.len())
        {
            return Err(invalid(
                "Choose an existing absolute output_dir, 1..8 candidates, parallel 1..2 and timeout_seconds 1..180",
            ));
        }
        let mut ids = HashSet::new();
        for candidate in &self.candidates {
            if candidate.id.is_empty()
                || candidate.id.len() > 64
                || !ids.insert(&candidate.id)
                || !candidate
                    .id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            {
                return Err(invalid(
                    "Candidate IDs must be unique filename-safe ASCII identifiers, 1..64 characters",
                ));
            }
            if !matches!(
                candidate.subtitle["provider"].as_str(),
                Some("subdl" | "subsource" | "subscene" | "stremio_opensubtitles")
            ) || serde_json::to_vec(&candidate.subtitle)
                .map_or(true, |bytes| bytes.len() > 32768)
            {
                return Err(invalid(
                    "Supply explicit bounded subtitle records from a supported provider",
                ));
            }
            let uri = candidate.subtitle["download_url"]
                .as_str()
                .or_else(|| candidate.subtitle["page_url"].as_str());
            let url = uri.and_then(|s| url::Url::parse(s).ok()).filter(|url| {
                url.scheme() == "https"
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none()
            });
            if url.is_none()
                || candidate
                    .archive_member
                    .as_ref()
                    .is_some_and(|s| s.is_empty() || s.len() > 4096)
            {
                return Err(invalid(
                    "Each selected subtitle needs an HTTPS URL and, if supplied, an exact archive_member",
                ));
            }
        }
        // Validate the reference and all comparison limits BEFORE any file writes.
        self.comparison(vec![SubtitleCandidate {
            id: "validation".into(),
            path: "validation.srt".into(),
        }])
        .validate()
    }
}

async fn bounded_call(
    bridge: &ExecutionBridge,
    tool: &str,
    arguments: Value,
    ffprobe: &Path,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
) -> Value {
    if cancel.is_cancelled() {
        return json!({"state":"cancelled"});
    }
    if tokio::time::Instant::now() >= deadline {
        return json!({"state":"timed_out","side_effects_unknown":false});
    }
    match tokio::time::timeout_at(
        deadline,
        bridge.call(tool, arguments, ffprobe, cancel.clone()),
    )
    .await
    {
        Ok(value) => value,
        Err(_) => json!({"state":"timed_out","side_effects_unknown":true}),
    }
}

async fn prepare_candidate<F: std::future::Future<Output = Value>>(
    candidate: SelectedSubtitle,
    request: &PrepareSubtitlesRequest,
    bridge: &ExecutionBridge,
    ffprobe: &Path,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
    download: &impl Fn(Value, CancellationToken, tokio::time::Instant) -> F,
) -> (Value, Option<SubtitleCandidate>) {
    let started = Instant::now();
    let mut arguments = json!({"subtitle":candidate.subtitle,"output_dir":request.output_dir,"basename":candidate.id});
    if let Some(member) = candidate.archive_member {
        arguments["archive_member"] = json!(member);
    }
    let downloaded = download(arguments, cancel.clone(), deadline).await;
    let mut result = json!({"id":candidate.id,"download":downloaded,"state":downloaded["state"]});
    let mut path = downloaded["files"]
        .as_array()
        .filter(|files| files.len() == 1)
        .and_then(|files| files[0].as_str())
        .map(PathBuf::from);
    if downloaded["state"] != "completed" {
        path = None;
    }
    if request.repair_encoding
        && downloaded["encoding_status"] == "suspected_mojibake"
        && let Some(original) = path.as_ref()
    {
        let repaired = bounded_call(
            bridge,
            "subtitle_repair_encoding",
            json!({"subtitle_path":original}),
            ffprobe,
            cancel,
            deadline,
        )
        .await;
        path = if repaired["state"] == "completed" {
            repaired["output_file"].as_str().map(PathBuf::from)
        } else {
            None
        };
        result["state"] = repaired["state"].clone();
        result["encoding_repair"] = repaired;
    }
    if let Some(path) = &path {
        result["path"] = json!(path);
    }
    result["elapsed_ms"] = json!(started.elapsed().as_millis());
    (
        result,
        path.map(|path| SubtitleCandidate {
            id: candidate.id,
            path,
        }),
    )
}

pub(crate) async fn prepare(
    arguments: Value,
    bridge: &ExecutionBridge,
    ffprobe: &Path,
    runtime: &TorrentRuntime,
    pool: Option<&TorrentPool>,
    cancel: CancellationToken,
) -> Value {
    let download = |arguments, cancel, deadline| async move {
        bounded_call(
            bridge,
            "subtitle_download",
            arguments,
            ffprobe,
            &cancel,
            deadline,
        )
        .await
    };
    Box::pin(prepare_with_download(
        arguments, bridge, ffprobe, runtime, pool, cancel, &download,
    ))
    .await
}

async fn prepare_with_download<F: std::future::Future<Output = Value>>(
    arguments: Value,
    bridge: &ExecutionBridge,
    ffprobe: &Path,
    runtime: &TorrentRuntime,
    pool: Option<&TorrentPool>,
    cancel: CancellationToken,
    download: &impl Fn(Value, CancellationToken, tokio::time::Instant) -> F,
) -> Value {
    let started = Instant::now();
    let request = match serde_json::from_value::<PrepareSubtitlesRequest>(arguments).and_then(
        |request| {
            request
                .validate()
                .map(|_| request)
                .map_err(serde::de::Error::custom)
        },
    ) {
        Ok(value) => value,
        Err(error) => {
            return json!({"state":"failed","error":{"code":"invalid_request","message":error.to_string()}});
        }
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(request.timeout_seconds);
    let mut prepared = futures_util::stream::iter(request.candidates.iter().cloned().enumerate())
        .map(|(index, candidate)| {
            let request = &request;
            let cancel = &cancel;
            async move {
                (
                    index,
                    prepare_candidate(
                        candidate, request, bridge, ffprobe, cancel, deadline, download,
                    )
                    .await,
                )
            }
        })
        .buffer_unordered(request.parallel)
        .collect::<Vec<_>>()
        .await;
    prepared.sort_by_key(|(index, _)| *index);
    let mut results = Vec::new();
    let mut candidates = Vec::new();
    for (_, (result, candidate)) in prepared {
        results.push(result);
        if let Some(candidate) = candidate {
            candidates.push(candidate);
        }
    }
    let downloads_ms = started.elapsed().as_millis();
    let ready = candidates.len();
    let all_ready = ready == request.candidates.len();
    let remaining = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .as_secs();
    let comparison = if ready > 0 && remaining > 0 && !cancel.is_cancelled() {
        let mut comparison = request.comparison(candidates);
        comparison.limits.timeout_seconds = comparison.limits.timeout_seconds.min(remaining);
        if let Some(file) = &request.provider_file {
            let mut arguments = serde_json::to_value(comparison).expect("validated comparison fields");
            let arguments_object = arguments.as_object_mut().expect("comparison fields");
            arguments_object.remove("source");
            arguments_object.insert("provider_file".into(), file.clone());
            match tokio::time::timeout_at(
                deadline,
                bridge.call("compare_stream_subtitles", arguments, ffprobe, cancel.clone()),
            ).await {
                Ok(value) => value,
                Err(_) => json!({"state":"timed_out","side_effects_unknown":false}),
            }
        } else {
            match crate::media::subtitles::compare(comparison, ffprobe, runtime, pool, cancel.clone()).await {
                Ok(value) => value,
                Err(error) => json!({"state":"failed","error":{
                    "code":"subtitle_comparison_failed","message":error.to_string()
                }}),
            }
        }
    } else {
        json!({"state":"skipped","reason":if ready == 0 { "no_prepared_candidates" } else { "deadline_or_cancellation" }})
    };
    let state = if cancel.is_cancelled() {
        "cancelled"
    } else if all_ready && comparison["state"] == "completed" {
        "completed"
    } else if ready > 0 {
        "partial"
    } else if results.iter().any(|r| r["state"] == "needs_selection") {
        "needs_selection"
    } else {
        "failed"
    };
    json!({"schema_version":1,"operation":"prepare_subtitles","state":state,"results":results,"comparison":comparison,
        "elapsed_ms":started.elapsed().as_millis(),"downloads_ms":downloads_ms,"repair_encoding_requested":request.repair_encoding,
        "selection_applied":false,"timing_changes_applied":false,"next_action":"agent_review_results"})
}

pub(crate) fn schema() -> Value {
    let mut schema = crate::media::subtitles::schema();
    let props = schema["properties"].as_object_mut().unwrap();
    props.remove("refresh_reference");
    props.insert("provider_file".into(), provider_files::file_selector_schema());
    props.insert("candidates".into(), json!({"type":"array","minItems":1,"maxItems":8,"items":{"type":"object","properties":{"id":{"type":"string","pattern":"^[A-Za-z0-9_-]{1,64}$"},"subtitle":{"type":"object","description":"Exact selected provider record with download_url or SubScene page_url"},"archive_member":{"type":"string"}},"required":["id","subtitle"],"additionalProperties":false}}));
    props.insert("output_dir".into(), json!({"type":"string","description":"Existing absolute directory; targets must not already exist"}));
    props.insert("repair_encoding".into(), json!({"type":"boolean","default":false,"description":"Explicitly repair diagnosed reversible mojibake in a new copy"}));
    props.insert("timeout_seconds".into(), json!({"type":"integer","minimum":1,"maximum":180,"default":60,"description":"Total download, repair and comparison deadline"}));
    props.insert(
        "parallel".into(),
        json!({"type":"integer","minimum":1,"maximum":2,"default":2}),
    );
    schema["required"] = json!(["candidates", "output_dir"]);
    schema["allOf"] = json!([{"oneOf":[{"required":["source"]},{"required":["provider_file"]}]}]);
    schema
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(dir: &Path) -> Value {
        json!({"source":{"kind":"media","input":{"kind":"local_file","path":"missing.mkv"}},"stream_index":2,
            "output_dir":dir,"candidates":[{"id":"chosen","subtitle":{"provider":"subdl","download_url":"https://example.invalid/chosen.ass"}}]})
    }
    #[test]
    fn tagged_preparation_passes_the_validated_selector_to_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let mut tagged = arguments(dir.path());
        tagged["tagged_language"] = json!("en");
        let both = serde_json::from_value::<PrepareSubtitlesRequest>(tagged.clone()).unwrap();
        assert!(both.validate().is_err());
        tagged.as_object_mut().unwrap().remove("stream_index");
        let request = serde_json::from_value::<PrepareSubtitlesRequest>(tagged).unwrap();
        request.validate().unwrap();
        let comparison = request.comparison(Vec::new());
        assert_eq!(comparison.tagged_language.as_deref(), Some("en"));
        assert_eq!(comparison.stream_index, None);
    }

    #[test]
    fn preparation_accepts_an_exact_owned_file_instead_of_a_media_source() {
        let dir = tempfile::tempdir().unwrap();
        let mut owned = arguments(dir.path());
        owned["provider_file"] = json!({"service":"torbox","transfer_id":"42","file_id":"7"});
        let parse = |value| serde_json::from_value::<PrepareSubtitlesRequest>(value).unwrap();
        assert!(parse(owned.clone()).validate().is_err());
        owned.as_object_mut().unwrap().remove("source");
        assert!(parse(owned.clone()).validate().is_ok());
        owned["provider_file"]["url"] = json!("https://example.invalid/private");
        assert!(parse(owned).validate().is_err());
    }
    #[test]
    fn rejects_bad_candidates_and_reference_before_writing_any_files() {
        let dir = tempfile::tempdir().unwrap();
        let valid = arguments(dir.path());
        serde_json::from_value::<PrepareSubtitlesRequest>(valid.clone())
            .unwrap()
            .validate()
            .unwrap();
        for (key, value) in [
            ("candidates", json!([])),
            (
                "candidates",
                json!([
                    valid["candidates"][0].clone(),
                    valid["candidates"][0].clone()
                ]),
            ),
            ("stream_index", json!(10001)),
            ("parallel", json!(3)),
            ("timeout_seconds", json!(0)),
            ("output_dir", json!("relative")),
        ] {
            let mut request = valid.clone();
            request[key] = value;
            assert!(
                serde_json::from_value::<PrepareSubtitlesRequest>(request)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        let mut bad = valid.clone();
        bad["candidates"][0]["subtitle"]["download_url"] = json!("http://example.invalid/a");
        assert!(
            serde_json::from_value::<PrepareSubtitlesRequest>(bad)
                .unwrap()
                .validate()
                .is_err()
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn preserves_successful_files_and_archive_selection_when_another_candidate_fails() {
        let dir = tempfile::tempdir().unwrap();
        let bridge = ExecutionBridge {
            python: "missing-python".into(),
            skill_directory: dir.path().into(),
        };
        let download = |request: Value, _: CancellationToken, _: tokio::time::Instant| async move {
            match request["subtitle"]["id"].as_str().unwrap() {
                "zip" => {
                    json!({"state":"needs_selection","archive_members":[{"name":"E01.ass","size_bytes":50},{"name":"E02.ass","size_bytes":50}]})
                }
                "bad" => json!({"state":"failed","error":{"code":"source_unavailable"}}),
                _ => {
                    let folder = Path::new(request["output_dir"].as_str().unwrap());
                    let file =
                        folder.join(format!("{}.srt", request["basename"].as_str().unwrap()));
                    std::fs::write(&file, "1\n00:00:01,000 --> 00:00:02,000\nChosen subtitle\n")
                        .unwrap();
                    json!({"state":"completed","files":[file]})
                }
            }
        };
        let mut request = arguments(dir.path());
        request["candidates"] = json!([{"id":"good","subtitle":{"id":"good","provider":"subdl","download_url":"https://example.invalid/good"}},{"id":"zip","subtitle":{"id":"zip","provider":"subdl","download_url":"https://example.invalid/zip"}},{"id":"bad","subtitle":{"id":"bad","provider":"subdl","download_url":"https://example.invalid/bad"}}]);
        let value = prepare_with_download(
            request,
            &bridge,
            Path::new("missing-ffprobe"),
            &TorrentRuntime::bundled(),
            None,
            CancellationToken::new(),
            &download,
        )
        .await;
        assert_eq!(value["state"], "partial");
        assert_eq!(value["results"][0]["id"], "good");
        assert!(dir.path().join("good.srt").is_file());
        assert_eq!(value["results"][1]["state"], "needs_selection");
        assert_eq!(
            value["results"][1]["download"]["archive_members"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(value["results"][2]["state"], "failed");
        assert_eq!(value["comparison"]["state"], "failed");
        assert_eq!(value["selection_applied"], false);
    }

    #[tokio::test]
    async fn cancellation_does_not_start_downloads_or_modify_files() {
        let dir = tempfile::tempdir().unwrap();
        let bridge = ExecutionBridge {
            python: "missing-python".into(),
            skill_directory: dir.path().into(),
        };
        let cancel = CancellationToken::new();
        cancel.cancel();
        let value = prepare(
            arguments(dir.path()),
            &bridge,
            Path::new("missing"),
            &TorrentRuntime::bundled(),
            None,
            cancel,
        )
        .await;
        assert_eq!(value["state"], "cancelled");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
