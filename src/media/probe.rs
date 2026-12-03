use super::{
    MediaInput, MediaInspectionReport, MediaInspectionRequest,
    gateway::ReadGateway,
    inspection_cache::{FileFingerprint, InspectionCache},
    report::build_report,
};
use crate::SearchError;
use std::{
    path::Path,
    process::Stdio,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
};
use tokio_util::sync::CancellationToken;

pub struct InspectionOutcome {
    pub report: Option<MediaInspectionReport>,
    pub failure_code: Option<String>,
    pub diagnostic: Option<String>,
}

async fn capped(mut reader: impl AsyncRead + Unpin, cap: u64) -> Result<Vec<u8>, SearchError> {
    let mut data = Vec::new();
    (&mut reader).take(cap + 1).read_to_end(&mut data).await?;
    if data.len() as u64 > cap {
        return Err(SearchError::Runtime("ffprobe output limit exceeded".into()));
    }
    Ok(data)
}

pub async fn inspect_media(
    request: MediaInspectionRequest,
    ffprobe: &Path,
    cancellation: CancellationToken,
) -> Result<InspectionOutcome, SearchError> {
    request.validate()?;
    if cancellation.is_cancelled() {
        return Ok(InspectionOutcome {
            report: None,
            failure_code: Some("cancelled".into()),
            diagnostic: None,
        });
    }
    let (fingerprint, filename) = match &request.input {
        MediaInput::LocalFile { path } => (
            FileFingerprint::read(path),
            path.file_name().and_then(|name| name.to_str()),
        ),
        _ => (None, None),
    };
    let cache = fingerprint
        .as_ref()
        .and_then(|file| InspectionCache::local(file, filename, ffprobe));
    if let Some(cache) = &cache
        && let Some(report) = cache.lookup(&request.limits, &request.selection).await
        && let MediaInput::LocalFile { path } = &request.input
        && fingerprint == FileFingerprint::read(path)
    {
        if cancellation.is_cancelled() {
            return Ok(InspectionOutcome {
                report: None,
                failure_code: Some("cancelled".into()),
                diagnostic: None,
            });
        }
        return Ok(InspectionOutcome {
            report: Some(report),
            failure_code: None,
            diagnostic: None,
        });
    }
    let mut outcome = Box::pin(probe_media(&request, ffprobe, cancellation.clone())).await?;
    if let Some(name) = filename
        && outcome.failure_code.is_none()
        && let Some(report) = &mut outcome.report
    {
        report.check_filename(name);
    }
    if let Some(cache) = &cache
        && let MediaInput::LocalFile { path } = &request.input
        && fingerprint == FileFingerprint::read(path)
        && !cancellation.is_cancelled()
    {
        cache.save(&outcome).await;
    }
    Ok(outcome)
}

async fn probe_media(
    request: &MediaInspectionRequest,
    ffprobe: &Path,
    cancellation: CancellationToken,
) -> Result<InspectionOutcome, SearchError> {
    let started = Instant::now();
    // The deadline includes DNS/TLS and remote-size discovery, not just ffprobe.
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(request.limits.timeout_seconds);
    let gateway = tokio::select! {
        _ = cancellation.cancelled() => return Ok(InspectionOutcome { report: None, failure_code: Some("cancelled".into()), diagnostic: None }),
        output = tokio::time::timeout_at(deadline, ReadGateway::start(&request.input, request.limits.max_read_bytes)) => match output {
            Ok(value) => value?,
            Err(_) => return Ok(InspectionOutcome { report: None, failure_code: Some("probe_timeout".into()), diagnostic: None }),
        }
    };
    let projection = tokio::select! {
        _ = cancellation.cancelled() => {
            gateway.stop().await;
            return Ok(InspectionOutcome { report: None, failure_code: Some("cancelled".into()), diagnostic: None });
        },
        // Keep this nested HTTP/parser state machine off the caller's stack.
        // Agent requests already contain several bounded async layers; on
        // Windows their debug frames can otherwise overflow the main stack.
        output = tokio::time::timeout_at(deadline, Box::pin(super::matroska::probe_input(&gateway))) => match output {
            Err(_) => {
                gateway.stop().await;
                return Ok(InspectionOutcome { report: None, failure_code: Some("probe_timeout".into()), diagnostic: None });
            },
            Ok(Ok(value)) => value,
            // Unsupported layouts retain the original probe with the SAME byte
            // accounting and deadline. No automatic budget or timeout increases.
            Ok(Err(_)) => None,
        }
    };
    let mut command = Command::new(ffprobe);
    command
        .kill_on_drop(true)
        .stdin(if projection.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    command
        .args([
            "-v",
            "error",
            "-of",
            "json",
            "-show_streams",
            "-show_format",
            "-show_error",
            "-protocol_whitelist",
            "http,tcp,pipe",
            "-format_whitelist",
            "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,mpegts,avi,mpeg,ogg,flac,wav",
            "-threads",
            "1",
            "-max_alloc",
            "67108864",
            "-probesize",
            "5000000",
            "-analyzeduration",
            "5000000",
        ])
        // A cold torrent may need much longer than five seconds for its first piece.
        // The outer deadline still bounds the whole operation and cancels the gateway.
        .arg("-rw_timeout")
        .arg((request.limits.timeout_seconds * 1_000_000).to_string())
        .arg("-i")
        .arg(if projection.is_some() {
            "pipe:0"
        } else {
            &gateway.url
        });
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            gateway.stop().await;
            return Err(SearchError::Runtime(format!(
                "Cannot start ffprobe: {error}"
            )));
        }
    };
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let stdin = child.stdin.take();
    let input = async {
        if let (Some(mut stdin), Some(projection)) = (stdin, projection.as_ref()) {
            if let Err(error) = stdin.write_all(&projection.bytes).await {
                // FFprobe can finish after enough packets without consuming the
                // remainder of the bounded sample. Its output/status decide
                // success; a closed pipe alone must not discard a valid report.
                if error.kind() != std::io::ErrorKind::BrokenPipe {
                    return Err(error);
                }
            }
            stdin.shutdown().await?;
        }
        Ok::<_, std::io::Error>(())
    };
    let work = async {
        let (out, err, status, _) = tokio::try_join!(
            capped(stdout, 2 * 1024 * 1024),
            capped(stderr, 128 * 1024),
            async { child.wait().await.map_err(SearchError::from) },
            async { input.await.map_err(SearchError::from) },
        )?;
        Ok::<_, SearchError>((out, err, status.success()))
    };
    let result = tokio::select! {
        _ = cancellation.cancelled() => Err("cancelled"),
        output = tokio::time::timeout_at(deadline, work) => match output {
            Err(_) => Err("probe_timeout"), Ok(output) => Ok(output),
        }
    };
    let _ = child.kill().await;
    let _ = child.wait().await;
    let state = gateway.state.clone();
    let size = gateway.size;
    gateway.stop().await;
    let bytes = state.bytes_read.load(Ordering::Relaxed);
    let requests = state.requests.load(Ordering::Relaxed);
    let read_failure = state.failure.lock().unwrap().clone();
    let (stdout, stderr, successful) = match result {
        Err(code) => {
            return Ok(InspectionOutcome {
                report: None,
                failure_code: Some(code.into()),
                diagnostic: read_failure,
            });
        }
        Ok(Err(error)) => return Err(error),
        Ok(Ok(output)) => output,
    };
    let raw = serde_json::from_slice(&stdout).unwrap_or(serde_json::Value::Null);
    let kind = match &request.input {
        MediaInput::LocalFile { .. } => "local_file",
        MediaInput::DownloadService { .. } => "download_service",
        MediaInput::RemoteHttps { .. } => "remote_https",
    };
    let mut report = build_report(raw, &request.selection, size, kind);
    let failure_code = read_failure
        .as_ref()
        .map(|message| {
            if message == "read_budget_exceeded" {
                "read_budget_exceeded"
            } else {
                "source_read_failed"
            }
        })
        .or_else(|| {
            if !successful || report.is_none() {
                Some("probe_failed")
            } else if !stderr.is_empty() {
                Some("probe_diagnostics")
            } else {
                None
            }
        })
        .map(str::to_owned);
    if let Some(report) = &mut report {
        if let Some(projection) = &projection {
            report.probe_method = "matroska_compact_headers".into();
            // A pipe has no original file length. Derive the aggregate bitrate
            // from the verified source size and the original Segment duration.
            if let Some(duration) = report.format.duration_seconds.filter(|value| *value > 0.0) {
                report.format.overall_bitrate_bps = super::MediaValue {
                    value: Some((size as f64 * 8.0 / duration).round() as u64),
                    basis: "derived_from_size_and_duration".into(),
                };
            }
            if projection.omitted_font_payloads > 0 {
                report
                    .limitations
                    .push("attachment_font_payloads_not_read".into());
            }
        }
        report.check_headers();
        report.read_bytes_charged = bytes;
        report.read_requests = requests;
        report.read_budget_bytes = request.limits.max_read_bytes;
        report.elapsed_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        if let Some(code) = &failure_code {
            report.limitations.push(code.clone());
        }
    }
    let diagnostic = read_failure.or_else(|| {
        if stderr.is_empty() {
            None
        } else {
            Some(String::from_utf8_lossy(&stderr).trim().to_owned())
        }
    });
    Ok(InspectionOutcome {
        report,
        failure_code,
        diagnostic,
    })
}
