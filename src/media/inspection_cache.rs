//! Persistent, best-effort cache of successful bounded media probes.
use super::{
    MediaInspectionLimits, MediaInspectionReport, StreamSelection,
    probe::InspectionOutcome,
    report::{InspectionCacheHit, selection},
    validate_inspection_parameters,
};
use crate::torrent::TorrentFile;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const CACHE_VERSION: u32 = 3;
const TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_ENTRY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CACHE_BYTES: u64 = 128 * 1024 * 1024;
static LAST_PRUNE: Mutex<Option<SystemTime>> = Mutex::new(None);

#[derive(Serialize, PartialEq, Eq)]
pub(super) struct FileFingerprint {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
}

impl FileFingerprint {
    pub(super) fn read(path: &Path) -> Option<Self> {
        let path = path.canonicalize().ok()?;
        let metadata = path.metadata().ok()?;
        if !metadata.is_file() || metadata.len() == 0 {
            return None;
        }
        Some(Self {
            path,
            size: metadata.len(),
            modified: metadata.modified().ok()?,
            created: metadata.created().ok(),
        })
    }

    fn executable(path: &Path) -> Option<Self> {
        if path.components().count() != 1 {
            return Self::read(path);
        }
        // A bare executable is resolved by the OS. Bypass caching when that
        // resolution cannot be tied to an actual file.
        std::env::var_os("PATH")
            .iter()
            .flat_map(std::env::split_paths)
            .find_map(|directory| {
                let candidate = directory.join(path);
                Self::read(&candidate).or_else(|| {
                    (cfg!(windows) && path.extension().is_none())
                        .then(|| Self::read(&candidate.with_extension("exe")))
                        .flatten()
                })
            })
    }
}

#[derive(Serialize, Deserialize)]
struct CacheEntry {
    saved_at: u64,
    report: MediaInspectionReport,
}

pub(crate) struct InspectionCache(PathBuf);

impl InspectionCache {
    fn for_identity(identity: impl Serialize, ffprobe: &Path) -> Option<Self> {
        let root = std::env::var_os("TORRENTX_INSPECTION_CACHE_DIR")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let directory = std::env::var_os("LOCALAPPDATA")
                    .or_else(|| std::env::var_os("XDG_CACHE_HOME"))
                    .map(PathBuf::from)
                    .or_else(|| {
                        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache"))
                    })?;
                Some(directory.join("torrent-search/inspection-reports"))
            })?;
        let executable = FileFingerprint::executable(ffprobe)?;
        let key = serde_json::to_vec(&(CACHE_VERSION, executable, identity)).ok()?;
        Some(Self(root.join(format!("{:x}.json", Sha256::digest(key)))))
    }

    pub(super) fn local(
        file: &FileFingerprint,
        requested_name: Option<&str>,
        ffprobe: &Path,
    ) -> Option<Self> {
        // Aliases can claim different properties in the filename of the same file.
        Self::for_identity(("local_file", file, requested_name), ffprobe)
    }

    pub(crate) fn torrent(hash: &str, file: &TorrentFile, ffprobe: &Path) -> Option<Self> {
        Self::for_identity(
            ("torrent_file", hash.to_ascii_lowercase(), file.id, &file.path, file.size_bytes),
            ffprobe,
        )
    }

    pub(crate) fn provider(hash: &str, stream: &serde_json::Value, ffprobe: &Path) -> Option<Self> {
        if hash.len() != 40 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let size = stream["size_bytes"].as_u64().filter(|size| *size > 0)?;
        Self::for_identity(
            (
                "provider_file",
                hash.to_ascii_lowercase(),
                stream["service"].as_str()?,
                stream["transfer_id"].as_str()?,
                stream["file_id"].as_str()?,
                stream["filename"].as_str()?,
                size,
            ),
            ffprobe,
        )
    }

    pub(crate) async fn lookup(
        &self,
        limits: &MediaInspectionLimits,
        requested: &StreamSelection,
    ) -> Option<MediaInspectionReport> {
        validate_inspection_parameters(limits, requested).ok()?;
        let path = self.0.clone();
        let mut entry = tokio::task::spawn_blocking(move || {
            let file = fs::File::open(path).ok()?;
            let metadata = file.metadata().ok()?;
            if metadata.modified().ok()?.elapsed().ok()? >= TTL || metadata.len() > MAX_ENTRY_BYTES
            {
                return None;
            }
            serde_json::from_reader::<_, CacheEntry>(file.take(MAX_ENTRY_BYTES + 1)).ok()
        })
        .await
        .ok()??;
        let age = epoch_seconds()?.checked_sub(entry.saved_at)?;
        if age >= TTL.as_secs() {
            return None;
        }
        // Track selection is a view of the same report, not a probe input.
        let report = &mut entry.report;
        report.selection = selection(&report.streams, requested);
        report.read_budget_bytes = limits.max_read_bytes;
        report.read_bytes_charged = 0;
        report.read_requests = 0;
        report.elapsed_ms = 0;
        report.inspection_cache = Some(InspectionCacheHit { age_seconds: age });
        Some(entry.report)
    }

    pub(crate) async fn save(&self, outcome: &InspectionOutcome) {
        let Some(report) = outcome
            .report
            .as_ref()
            .filter(|report| outcome.failure_code.is_none() && report.inspection_cache.is_none())
        else {
            return;
        };
        let Some(saved_at) = epoch_seconds() else {
            return;
        };
        let path = self.0.clone();
        let _ = tokio::task::spawn_blocking({
            let entry = CacheEntry {
                saved_at,
                report: report.clone(),
            };
            move || -> Option<()> {
                let directory = path.parent()?;
                fs::create_dir_all(directory).ok()?;
                let bytes = serde_json::to_vec(&entry).ok()?;
                if bytes.len() as u64 > MAX_ENTRY_BYTES {
                    return None;
                }
                let mut staging = tempfile::NamedTempFile::new_in(directory).ok()?;
                staging.write_all(&bytes).ok()?;
                staging.persist(&path).ok()?;
                prune(directory);
                Some(())
            }
        })
        .await;
    }
}

fn epoch_seconds() -> Option<u64> {
    Some(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs())
}

fn prune(directory: &Path) {
    let now = SystemTime::now();
    {
        let mut last = LAST_PRUNE.lock().unwrap_or_else(|e| e.into_inner());
        if last
            .and_then(|time| now.duration_since(time).ok())
            .is_some_and(|age| age < Duration::from_secs(300))
        {
            return;
        }
        *last = Some(now);
    }
    let Ok(files) = fs::read_dir(directory) else {
        return;
    };
    let mut live = Vec::new();
    let mut total = 0u64;
    for file in files.flatten() {
        let path = file.path();
        let is_cache_entry = path.extension() == Some(OsStr::new("json"))
            && path
                .file_stem()
                .and_then(OsStr::to_str)
                .is_some_and(|stem| {
                    stem.len() == 64 && stem.bytes().all(|byte| byte.is_ascii_hexdigit())
                });
        if !is_cache_entry || !file.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let Ok(metadata) = file.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if now.duration_since(modified).is_ok_and(|age| age >= TTL)
            || metadata.len() > MAX_ENTRY_BYTES
        {
            let _ = fs::remove_file(path);
        } else {
            total = total.saturating_add(metadata.len());
            live.push((modified, metadata.len(), path));
        }
    }
    if total > MAX_CACHE_BYTES {
        live.sort_unstable();
        for (_, size, path) in live {
            if fs::remove_file(path).is_ok() {
                total -= size;
            }
            if total <= MAX_CACHE_BYTES {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::report::build_report;
    use serde_json::json;

    #[tokio::test]
    async fn ignores_expired_corrupt_and_partial_reports() {
        let directory = tempfile::tempdir().unwrap();
        let cache = InspectionCache(directory.path().join("fixture.json"));
        let limits = MediaInspectionLimits::default();
        let selection = StreamSelection::default();
        let report = build_report(
            json!({"streams":[{"index":0,"codec_type":"audio"}]}),
            &selection,
            1,
            "local_file",
        )
        .unwrap();
        let mut outcome = InspectionOutcome {
            report: Some(report.clone()),
            failure_code: Some("probe_diagnostics".into()),
            diagnostic: None,
        };
        cache.save(&outcome).await;
        assert!(!cache.0.exists());

        outcome.failure_code = None;
        cache.save(&outcome).await;
        assert!(cache.lookup(&limits, &selection).await.is_some());
        let stale = CacheEntry {
            saved_at: epoch_seconds().unwrap() - TTL.as_secs(),
            report,
        };
        fs::write(&cache.0, serde_json::to_vec(&stale).unwrap()).unwrap();
        assert!(cache.lookup(&limits, &selection).await.is_none());

        fs::write(&cache.0, b"{malformed").unwrap();
        assert!(cache.lookup(&limits, &selection).await.is_none());
        cache.save(&outcome).await;
        assert!(cache.lookup(&limits, &selection).await.is_some());
    }
}
