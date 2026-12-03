//! Fetch one sidecar through the existing torrent service, without a video download.
use super::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::Write;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TorrentSubtitleRequest {
    pub reference: TorrentReference,
    pub file_id: usize,
    pub output_path: PathBuf,
    #[serde(default)]
    pub limits: TorrentServiceLimits,
}

impl TorrentSubtitleRequest {
    pub fn validate(&self) -> Result<(), SearchError> {
        validate_reference(&self.reference)?;
        self.limits.validate()?;
        if self.file_id > 10000
            || self.output_path.file_name().is_none()
            || self.output_path.exists()
            || !is_text_subtitle(&self.output_path.to_string_lossy())
            || !self
                .output_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(std::path::Path::new("."))
                .is_dir()
        {
            return Err(SearchError::InvalidRequest(
                "Choose one subtitle file_id and a new .srt/.ass/.ssa/.vtt output in an existing directory".into()));
        }
        Ok(())
    }
}

fn is_text_subtitle(path: &str) -> bool {
    matches!(
        path.rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "srt" | "ass" | "ssa" | "vtt"
    )
}

pub async fn download(
    request: &TorrentSubtitleRequest,
    service: &dyn TorrentService,
    cancel: &CancellationToken,
) -> Result<serde_json::Value, TorrentFailure> {
    request.validate()?;
    let mut opened = None;
    let result = bounded(request.limits.timeout_seconds, cancel, async {
        let metadata = service.metadata(&request.reference).await?;
        let torrent = super::workflow::catalog(
            request.reference.clone(),
            request.reference.clone(),
            metadata,
        )?;
        let file = torrent.readable_file(request.file_id)?;
        let extension = |p: &str| p.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        if !is_text_subtitle(&file.path)
            || file.size_bytes > 8 * 1024 * 1024
            || extension(&file.path) != extension(&request.output_path.to_string_lossy())
        {
            return Err(TorrentFailure::new(
                "invalid_subtitle_file",
                "Select a nonempty text subtitle <=8 MiB; output must preserve its extension",
            ));
        }
        let input = service.open_file(&torrent, file).await?;
        opened = Some((torrent.clone(), file.clone()));
        let bytes = read_file(input, file.size_bytes).await?;
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        // create_new also protects against a file appearing while peers were read.
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&request.output_path)?;
        if let Err(error) = output.write_all(&bytes).and_then(|_| output.sync_all()) {
            drop(output);
            let _ = std::fs::remove_file(&request.output_path);
            return Err(error.into());
        }
        Ok(
            json!({"operation":"torrent_subtitle_download", "state":"completed",
            "info_hash_v1":torrent.info_hash_v1,"file":file,"output_path":request.output_path,
            "bytes_written":bytes.len(),"sha256":format!("{:x}",Sha256::digest(&bytes)),
            "timing_status":"unknown","language_evidence":"not_inspected"}),
        )
    })
    .await;
    // Pair every successful open, including cancelled/failed range reads.
    let cleanup = match opened {
        Some((torrent, file)) => service.close_file(&torrent, &file).await,
        None => Ok(()),
    };
    match (result, cleanup) {
        (Ok(mut result), Err(error)) => {
            result["state"] = json!("partial");
            result["cleanup_error"] = json!({"code":error.code,"message":error.message});
            Ok(result)
        }
        (result, _) => result,
    }
}

async fn read_file(input: MediaInput, size: u64) -> Result<Vec<u8>, TorrentFailure> {
    match input {
        MediaInput::LocalFile { path } => {
            use tokio::io::AsyncReadExt;
            let file = tokio::fs::File::open(path).await?;
            let mut bytes = Vec::new();
            file.take(size + 1).read_to_end(&mut bytes).await?;
            if bytes.len() as u64 != size {
                return Err(TorrentFailure::new(
                    "subtitle_size_changed",
                    "Subtitle byte length differs from its catalog",
                ));
            }
            Ok(bytes)
        }
        input @ MediaInput::DownloadService { .. } => {
            crate::media::MediaInspectionRequest {
                input: input.clone(),
                limits: Default::default(),
                selection: Default::default(),
            }
            .validate()?;
            let MediaInput::DownloadService { url, size_bytes } = input else {
                unreachable!()
            };
            if size_bytes != size {
                return Err(TorrentFailure::new(
                    "subtitle_size_changed",
                    "Service size differs from catalog",
                ));
            }
            let client = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| {
                    TorrentFailure::new("subtitle_read_failed", "Cannot create local reader")
                })?;
            let mut response = client
                .get(url)
                .header("Range", format!("bytes=0-{}", size - 1))
                .header("Accept-Encoding", "identity")
                .send()
                .await
                .map_err(|_| {
                    TorrentFailure::new("subtitle_read_failed", "Torrent subtitle read failed")
                })?;
            let range = format!("bytes 0-{}/{size}", size - 1);
            if response.status() != 206
                || response
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    != Some(range.as_str())
                || response
                    .headers()
                    .get("content-encoding")
                    .is_some_and(|v| v != "identity")
            {
                return Err(TorrentFailure::new(
                    "invalid_subtitle_range",
                    "Torrent service did not return the selected file range",
                ));
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| {
                TorrentFailure::new("subtitle_read_failed", "Torrent subtitle read failed")
            })? {
                if bytes.len() as u64 + chunk.len() as u64 > size {
                    return Err(TorrentFailure::new(
                        "subtitle_size_changed",
                        "Subtitle exceeds catalog size",
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }
            if bytes.len() as u64 != size {
                return Err(TorrentFailure::new(
                    "subtitle_size_changed",
                    "Subtitle is truncated",
                ));
            }
            Ok(bytes)
        }
        _ => Err(TorrentFailure::new(
            "invalid_subtitle_source",
            "Expected the local torrent service",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    struct Service {
        path: PathBuf,
        hash: String,
        size: u64,
        opened: Mutex<Vec<usize>>,
        closed: AtomicUsize,
    }
    #[async_trait]
    impl TorrentService for Service {
        fn description(&self) -> TorrentServiceRun {
            unreachable!()
        }
        async fn metadata(&self, _: &TorrentReference) -> Result<TorrentMetadata, TorrentFailure> {
            Ok(TorrentMetadata {
                info_hash_v1: self.hash.clone(),
                name: Some("Fixture".into()),
                files: vec![
                    TorrentFile {
                        id: 0,
                        path: "movie.mkv".into(),
                        size_bytes: 1 << 30,
                        media_kind: "video".into(),
                    },
                    TorrentFile {
                        id: 1,
                        path: "movie.ar.srt".into(),
                        size_bytes: self.size,
                        media_kind: "subtitle".into(),
                    },
                ],
            })
        }
        async fn open_file(
            &self,
            _: &TorrentCatalog,
            file: &TorrentFile,
        ) -> Result<MediaInput, TorrentFailure> {
            self.opened.lock().unwrap().push(file.id);
            Ok(MediaInput::LocalFile {
                path: self.path.clone(),
            })
        }
        async fn close_file(
            &self,
            _: &TorrentCatalog,
            _: &TorrentFile,
        ) -> Result<(), TorrentFailure> {
            self.closed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn shutdown(&self) -> Result<(), TorrentFailure> {
            Ok(())
        }
    }
    fn fixture() -> (tempfile::TempDir, Service, TorrentSubtitleRequest) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("input.srt");
        let bytes = "1\n00:00:01,000 --> 00:00:02,000\nترجمة تجريبية\n";
        std::fs::write(&path, bytes).unwrap();
        let hash = "a".repeat(40);
        let request = TorrentSubtitleRequest {
            reference: TorrentReference::Magnet {
                uri: format!("magnet:?xt=urn:btih:{hash}"),
                info_hash_v1: Some(hash.clone()),
            },
            file_id: 1,
            output_path: temp.path().join("output.srt"),
            limits: Default::default(),
        };
        (
            temp,
            Service {
                path,
                hash,
                size: bytes.len() as u64,
                opened: Mutex::new(vec![]),
                closed: AtomicUsize::new(0),
            },
            request,
        )
    }
    #[tokio::test]
    async fn fetches_only_the_selected_subtitle_and_preserves_bytes() {
        let (_temp, service, request) = fixture();
        let value = download(&request, &service, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(value["state"], "completed");
        assert_eq!(*service.opened.lock().unwrap(), vec![1]);
        assert_eq!(service.closed.load(Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read(&request.output_path).unwrap(),
            std::fs::read(&service.path).unwrap()
        );
        assert_eq!(value["timing_status"], "unknown");
        assert_eq!(value["sha256"].as_str().unwrap().len(), 64);
    }
    #[tokio::test]
    async fn rejects_wrong_identity_video_index_oversize_and_overwrite_before_open() {
        for mode in ["identity", "video", "size", "overwrite", "extension"] {
            let (_temp, mut service, mut request) = fixture();
            match mode {
                "identity" => service.hash = "b".repeat(40),
                "video" => request.file_id = 0,
                "size" => service.size = 9 * 1024 * 1024,
                "overwrite" => std::fs::write(&request.output_path, b"user file").unwrap(),
                "extension" => {
                    request.output_path.set_extension("ass");
                }
                _ => unreachable!(),
            }
            assert!(
                download(&request, &service, &CancellationToken::new())
                    .await
                    .is_err(),
                "{mode}"
            );
            assert!(service.opened.lock().unwrap().is_empty(), "{mode}");
            if mode == "overwrite" {
                assert_eq!(std::fs::read(&request.output_path).unwrap(), b"user file");
            }
        }
    }
    #[tokio::test]
    async fn truncated_input_is_failure_and_closes_the_file() {
        let (_temp, service, request) = fixture();
        std::fs::write(&service.path, b"short").unwrap();
        assert_eq!(
            download(&request, &service, &CancellationToken::new())
                .await
                .unwrap_err()
                .code,
            "subtitle_size_changed"
        );
        assert!(!request.output_path.exists());
        assert_eq!(service.closed.load(Ordering::SeqCst), 1);
    }
    #[tokio::test]
    async fn cancellation_never_publishes_a_file() {
        let (_temp, service, request) = fixture();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(
            download(&request, &service, &cancel)
                .await
                .unwrap_err()
                .code,
            "cancelled"
        );
        assert!(!request.output_path.exists());
        assert!(service.opened.lock().unwrap().is_empty());
    }
}
