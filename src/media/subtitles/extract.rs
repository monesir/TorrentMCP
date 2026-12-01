//! Explicit, bounded extraction of indexed Matroska text subtitles.
//! Index coverage is reported separately from successful file creation.
use super::{SubtitleSamplingLimits, SubtitleSource};
use super::indexed_text::{Extraction, TrackSelector};
use crate::{
    SearchError,
    media::gateway::ReadGateway,
    torrent::{RqbitService, TorrentPool, TorrentRuntime, TorrentService, TorrentServiceLimits},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

fn limits() -> SubtitleSamplingLimits {
    SubtitleSamplingLimits {
        timeout_seconds: 30,
        max_read_bytes: 32 * 1024 * 1024,
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubtitleExtractRequest {
    pub source: SubtitleSource,
    pub stream_index: Option<u64>,
    pub tagged_language: Option<String>,
    pub output_path: PathBuf,
    #[serde(default = "limits")]
    pub limits: SubtitleSamplingLimits,
}

impl SubtitleExtractRequest {
    pub fn validate(&self) -> Result<(), SearchError> {
        super::SubtitleTracksRequest {
            source: self.source.clone(),
            limits: self.limits.clone(),
        }
        .validate()?;
        self.selector()?;
        if self.output_path.file_name().is_none()
            || self.output_path.try_exists()?
            || !matches!(
                self.output_path.extension().and_then(|s| s.to_str()),
                Some("srt" | "ass" | "ssa")
            )
            || !self
                .output_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(std::path::Path::new("."))
                .is_dir()
        {
            return Err(SearchError::InvalidRequest("Choose a NEW .srt/.ass/.ssa path in an existing directory; the extension must match the embedded codec".into()));
        }
        Ok(())
    }

    fn selector(&self) -> Result<TrackSelector, SearchError> {
        match (self.stream_index, self.tagged_language.as_deref()) {
            (Some(index @ 0..=10000), None) => Ok(TrackSelector::Index(index)),
            (None, Some(language)) => crate::media::normalize_language(language)
                .filter(|code| code.len() == 2)
                .map(TrackSelector::TaggedLanguage)
                .ok_or_else(|| SearchError::InvalidRequest("Use a language code such as en, eng, ar or ara".into())),
            _ => Err(SearchError::InvalidRequest(
                "Choose exactly one valid stream_index or a two-letter tagged_language such as ar".into()
            )),
        }
    }
}

pub async fn extract_subtitle(
    request: SubtitleExtractRequest,
    runtime: &TorrentRuntime,
    pool: Option<&TorrentPool>,
    cancel: CancellationToken,
) -> Result<Value, SearchError> {
    request.validate()?;
    let started = Instant::now();
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(request.limits.timeout_seconds);
    let mut service = None;
    let mut opened = None;
    let mut read_state = None;
    let selector = request.selector()?;
    let extension = request.output_path.extension().unwrap().to_str().unwrap();
    let reading = async {
        let input = match &request.source {
            SubtitleSource::Media { input } => input.clone(),
            SubtitleSource::Torrent { .. } | SubtitleSource::TorrentFile { .. } => {
                let limits = TorrentServiceLimits {
                    timeout_seconds: request.limits.timeout_seconds,
                };
                let active = match pool {
                    Some(pool) => pool.acquire(&cancel).await,
                    None => RqbitService::start(runtime, &limits, &cancel)
                        .await
                        .map(Arc::new),
                }
                .map_err(|e| SearchError::Runtime(e.code.into()))?;
                service = Some(active.clone());
                let (torrent, file_id) = request.source.catalog_selection(active.as_ref()).await?;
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
        let result = Box::pin(super::indexed_text::extract(
            &gateway,
            selector,
            extension,
        ))
        .await;
        let failure = gateway.state.failure.lock().unwrap().clone();
        gateway.stop().await;
        if let Some(failure) = failure {
            return Err(SearchError::Runtime(failure));
        }
        result
    };
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(SearchError::Runtime("cancelled".into())),
        result = tokio::time::timeout_at(deadline, Box::pin(reading)) => result.unwrap_or_else(|_| Err(SearchError::Runtime("reference_timeout".into()))),
    };
    let mut cleanup_ok = true;
    if let Some(active) = service {
        if let Some((torrent, file)) = opened {
            cleanup_ok &= matches!(
                tokio::time::timeout(Duration::from_secs(5), active.close_file(&torrent, &file))
                    .await,
                Ok(Ok(()))
            );
        }
        if let Some(pool) = pool {
            pool.touch().await;
        } else {
            cleanup_ok &= matches!(
                tokio::time::timeout(Duration::from_secs(5), active.shutdown()).await,
                Ok(Ok(()))
            );
        }
    }
    // No final or partial output exists until every indexed packet was read and
    // the owned torrent reader was closed. create_new also handles output races.
    let mut value = match result {
        Ok(Extraction::Text(bytes, mut value)) if cleanup_ok && !cancel.is_cancelled() => {
            let mut output = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&request.output_path)?;
            if let Err(error) = output.write_all(&bytes).and_then(|_| output.sync_all()) {
                drop(output);
                let _ = std::fs::remove_file(&request.output_path);
                return Err(error.into());
            }
            value["state"] = json!("completed");
            value["output_path"] = json!(request.output_path);
            value["bytes_written"] = json!(bytes.len());
            value["sha256"] = json!(format!("{:x}", Sha256::digest(&bytes)));
            value
        }
        Ok(Extraction::NeedsSelection(value)) if cleanup_ok && !cancel.is_cancelled() => value,
        Ok(_) => {
            json!({"state":if cancel.is_cancelled() {"cancelled"} else {"failed"},"reason":if cancel.is_cancelled() {"cancelled"} else {"reference_cleanup_failed"}})
        }
        Err(error) => {
            json!({"state":if cancel.is_cancelled() {"cancelled"} else {"partial"},"reason":extract_reason(error)})
        }
    };
    value["source_identity"] = request.source.identity();
    if let Some(index) = request.stream_index {
        value["stream_index"] = json!(index);
    }
    if request.tagged_language.is_some() {
        value["requested_language"] = json!(request.tagged_language);
        value["language_selection_evidence"] = json!("matroska_track_headers");
    }
    value["elapsed_ms"] = json!(started.elapsed().as_millis());
    value["read_bytes_charged"] = json!(
        read_state
            .as_ref()
            .map_or(0, |s| s.bytes_read.load(Ordering::Relaxed))
    );
    value["read_requests"] = json!(
        read_state
            .as_ref()
            .map_or(0, |s| s.requests.load(Ordering::Relaxed))
    );
    value["read_budget_bytes"] = json!(request.limits.max_read_bytes);
    if value["reason"] == "reference_timeout" {
        value["retry_guidance"] = timeout_retry_guidance(request.limits.timeout_seconds);
    }
    value["limitations"] = json!([
        "All indexed packets of the chosen track are extracted; an index alone does not prove complete track coverage",
        "No video/audio payload scan, OCR, font extraction, translation, encoding repair or timing shift",
        "P2P may fetch whole torrent pieces containing nearby data; the range budget measures requested reads"
    ]);
    Ok(value)
}

fn timeout_retry_guidance(timeout_seconds: u64) -> Value {
    json!({
        "repeat_identical_request":false,
        "larger_timeout_may_help":timeout_seconds < 120,
        "maximum_timeout_seconds":120,
        "max_larger_budget_retries_per_reference":1,
        "increase_read_budget_for_timeout":false,
        "after_exhaustion":"report_unverified_timing",
        "scope":"Same source/file/stream within this user request; a different output path does not change the reference"
    })
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn a_maximum_deadline_timeout_does_not_recommend_an_identical_retry() {
        let maximum = timeout_retry_guidance(120);
        assert_eq!(maximum["repeat_identical_request"], false);
        assert_eq!(maximum["larger_timeout_may_help"], false);
        assert_eq!(maximum["after_exhaustion"], "report_unverified_timing");
        assert_eq!(timeout_retry_guidance(60)["larger_timeout_may_help"], true);
    }
}

fn extract_reason(error: SearchError) -> String {
    let message = error.to_string();
    for code in [
        "subtitle_index_missing",
        "subtitle_index_incomplete",
        "subtitle_index_invalid",
        "subtitle_format_mismatch",
        "unsupported_reference_codec",
        "reference_stream_missing",
        "reference_output_limit",
    ] {
        if message.contains(code) {
            return code.into();
        }
    }
    super::safe_reason(error)
}

pub fn extract_schema() -> Value {
    let source = super::tracks_schema();
    json!({"type":"object","properties":{
        "source":source["properties"]["source"],
        "stream_index":{"type":"integer","minimum":0,"maximum":10000,"description":"Exact GLOBAL index from subtitle_tracks, not ordinal within subtitles"},
        "tagged_language":{"type":"string","pattern":"^[A-Za-z]{2,3}$","description":"Language code such as en, eng, ar or ara for one uniquely tagged subtitle track. Multiple, unsupported, forced or commentary tracks require selection."},
        "output_path":{"type":"string","description":"New .srt/.ass/.ssa path matching embedded codec, existing directory, no overwrite"},
        "limits":{"type":"object","properties":{"timeout_seconds":{"type":"integer","minimum":1,"maximum":120,"default":30},"max_read_bytes":{"type":"integer","minimum":65536,"maximum":134217728,"default":33554432}},"additionalProperties":false}
    },"required":["source","output_path"],"oneOf":[{"required":["stream_index"]},{"required":["tagged_language"]}],"additionalProperties":false})
}
