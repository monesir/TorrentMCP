//! Bounded subtitle-track discovery without FFprobe or media packet reads.
use super::{SubtitleSamplingLimits, SubtitleSource, matroska, safe_reason};
use crate::{
    SearchError,
    media::{MediaInput, MediaInspectionLimits, MediaInspectionRequest, gateway::ReadGateway},
    torrent::{RqbitService, TorrentPool, TorrentRuntime, TorrentService, TorrentServiceLimits},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

fn default_limits() -> SubtitleSamplingLimits {
    SubtitleSamplingLimits {
        timeout_seconds: 12,
        max_read_bytes: 2 * 1024 * 1024,
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubtitleTracksRequest {
    pub source: SubtitleSource,
    #[serde(default = "default_limits")]
    pub limits: SubtitleSamplingLimits,
}

impl SubtitleTracksRequest {
    pub fn validate(&self) -> Result<(), SearchError> {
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
        self.source.validate(&self.limits)
    }
}

pub async fn list_tracks(
    request: SubtitleTracksRequest,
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
    let mut stage = "source_acquisition";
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
                .map_err(|error| SearchError::Runtime(error.code.into()))?;
                service = Some(active.clone());
                stage = "catalog_verification";
                let (torrent, file_id) = request.source.catalog_selection(active.as_ref()).await?;
                let file = torrent.selected_file(file_id)?;
                stage = "file_open";
                let input = active
                    .open_file_on_demand(&torrent, file)
                    .await
                    .map_err(|error| SearchError::Runtime(error.code.into()))?;
                opened = Some((torrent.clone(), file.clone()));
                input
            }
        };
        stage = "track_headers";
        let gateway = ReadGateway::start(&input, request.limits.max_read_bytes).await?;
        read_state = Some(gateway.state.clone());
        let output = Box::pin(matroska::catalog(&gateway)).await;
        let failure = gateway.state.failure.lock().unwrap().clone();
        gateway.stop().await;
        if let Some(failure) = failure {
            return Err(SearchError::Runtime(failure));
        }
        output
    };
    let output = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(SearchError::Runtime("cancelled".into())),
        output = tokio::time::timeout_at(deadline, Box::pin(reading)) => output.unwrap_or_else(|_| Err(SearchError::Runtime("reference_timeout".into()))),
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
    let mut value = match output {
        Ok(Some(value)) => value,
        Ok(None) => {
            json!({"state":"partial","reason":"subtitle_track_headers_unsupported","tracks":[]})
        }
        Err(error) => {
            json!({"state":if cancel.is_cancelled() {"cancelled"} else {"partial"},"reason":safe_reason(error),"failure_stage":stage,"tracks":[]})
        }
    };
    if !cleanup_ok {
        value = json!({"state":"failed","reason":"reference_cleanup_failed","tracks":[]});
    }
    if value.get("state").is_none() {
        value["state"] = json!("completed");
    }
    value["source_identity"] = request.source.identity();
    value["elapsed_ms"] = json!(started.elapsed().as_millis());
    value["read_bytes_charged"] = json!(
        read_state
            .as_ref()
            .map_or(0, |state| state.bytes_read.load(Ordering::Relaxed))
    );
    value["read_requests"] = json!(
        read_state
            .as_ref()
            .map_or(0, |state| state.requests.load(Ordering::Relaxed))
    );
    value["read_budget_bytes"] = json!(request.limits.max_read_bytes);
    value["selection_applied"] = json!(false);
    value["limitations"] = json!([
        "Container language/title/disposition tags are claims, not text verification",
        "No video/audio packets or full subtitle/font payloads requested",
        "Track discovery does not establish timing compatibility",
        "Unsupported containers require an explicit inspection; no automatic packet-probe fallback"
    ]);
    Ok(value)
}

pub fn tracks_schema() -> Value {
    let comparison = super::schema();
    json!({"type":"object","properties":{
        "source":comparison["properties"]["source"],
        "limits":{"type":"object","properties":{
            "timeout_seconds":{"type":"integer","minimum":1,"maximum":120,"default":12},
            "max_read_bytes":{"type":"integer","minimum":65536,"maximum":134217728,"default":2097152}
        },"additionalProperties":false}
    },"required":["source"],"additionalProperties":false})
}
