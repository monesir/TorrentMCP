//! Local file scan evidence and a publication gate for managed downloads.
use super::aria2_completion::{FileSnapshot, lock_read};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, process::Command};

const SCAN_LIMIT: Duration = Duration::from_secs(120);
const OUTPUT_LIMIT: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Verdict {
    NoThreatReported,
    Detected,
    Unavailable,
    TimedOut,
    Inconclusive,
}

impl Verdict {
    fn label(self) -> &'static str {
        match self {
            Self::NoThreatReported => "no_threat_reported",
            Self::Detected => "detected",
            Self::Unavailable => "unavailable",
            Self::TimedOut => "timed_out",
            Self::Inconclusive => "inconclusive",
        }
    }
}

fn defender_path() -> Option<PathBuf> {
    let common = std::env::var_os("ProgramData").map(PathBuf::from)?;
    let platform = common.join("Microsoft/Windows Defender/Platform");
    let newest = fs::read_dir(platform)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let version = name
                .to_str()?
                .split(['.', '-'])
                .map(str::parse::<u64>)
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            let candidate = entry.path().join("MpCmdRun.exe");
            candidate.is_file().then_some((version, candidate))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, path)| path);
    newest.or_else(|| {
        let path =
            PathBuf::from(std::env::var_os("ProgramFiles")?).join("Windows Defender/MpCmdRun.exe");
        path.is_file().then_some(path)
    })
}

fn interpret(code: Option<i32>, output: &[u8], scanned: &Path) -> Verdict {
    let Ok(output) = std::str::from_utf8(output) else {
        return Verdict::Inconclusive;
    };
    let path = super::storage::display_path(scanned);
    let expected = format!("Scanning {path} found no threats.");
    let lines = || output.lines().map(str::trim);
    if lines().any(|line| line.starts_with("Threat detected:") || line.starts_with("Threat Name:"))
    {
        return Verdict::Detected;
    }
    if code == Some(0)
        && lines().any(|line| line == "Scan finished.")
        && lines().any(|line| line.eq_ignore_ascii_case(&expected))
    {
        Verdict::NoThreatReported
    } else {
        Verdict::Inconclusive
    }
}

async fn scan(path: &Path) -> Verdict {
    let Some(program) = defender_path() else {
        return Verdict::Unavailable;
    };
    let mut command = Command::new(program);
    command
        .args(["-Scan", "-ScanType", "3", "-DisableRemediation", "-File"])
        .arg(super::storage::display_path(path))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .kill_on_drop(true);
    let Ok(mut child) = command.spawn() else {
        return Verdict::Unavailable;
    };
    let Some(stdout) = child.stdout.take() else {
        return Verdict::Inconclusive;
    };
    let mut output = Vec::new();
    let mut bounded = stdout.take(OUTPUT_LIMIT + 1);
    let result = tokio::time::timeout(SCAN_LIMIT, async {
        bounded.read_to_end(&mut output).await?;
        if output.len() as u64 > OUTPUT_LIMIT {
            return Ok::<_, std::io::Error>(None);
        }
        child.wait().await.map(|status| status.code())
    })
    .await;
    match result {
        Ok(Ok(code)) if (output.len() as u64) <= OUTPUT_LIMIT => interpret(code, &output, path),
        Ok(_) => {
            let _ = child.kill().await;
            Verdict::Inconclusive
        }
        Err(_) => {
            let _ = child.kill().await;
            Verdict::TimedOut
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Risk {
    MediaContainer,
    Executable,
    Archive,
    Unclassified,
}

impl Risk {
    fn label(self) -> &'static str {
        match self {
            Self::MediaContainer => "recognized_media_header",
            Self::Executable => "executable_or_script",
            Self::Archive => "archive",
            Self::Unclassified => "unclassified",
        }
    }
}

fn classify(name: &str, bytes: &[u8]) -> Risk {
    let name = name.trim_end_matches([' ', '.']).to_ascii_lowercase();
    let extension = name.rsplit_once('.').map_or("", |(_, ext)| ext);
    if [
        "exe", "dll", "msi", "scr", "com", "bat", "cmd", "ps1", "vbs", "js", "lnk", "hta", "pif",
        "reg", "url", "jar", "apk", "sh", "py",
    ]
    .contains(&extension)
        || bytes.starts_with(b"MZ")
        || bytes.starts_with(b"\x7fELF")
        || bytes.starts_with(b"#!")
        || bytes.starts_with(b"\xd0\xcf\x11\xe0")
    {
        return Risk::Executable;
    }
    if ["zip", "7z", "rar", "iso", "tar", "gz", "epub"].contains(&extension)
        || bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"Rar!")
        || bytes.starts_with(b"7z\xbc\xaf\x27\x1c")
    {
        return Risk::Archive;
    }
    let signature = match extension {
        "mkv" | "webm" => bytes.starts_with(b"\x1a\x45\xdf\xa3"),
        "mp4" | "m4v" | "m4a" | "m4b" | "mov" => bytes.get(4..8) == Some(b"ftyp"),
        "flac" => bytes.starts_with(b"fLaC"),
        "ogg" | "opus" => bytes.starts_with(b"OggS"),
        "wav" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE"),
        "avi" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"AVI "),
        _ => false,
    };
    if signature {
        Risk::MediaContainer
    } else {
        Risk::Unclassified
    }
}

fn publication(risk: Risk, verdict: Verdict) -> &'static str {
    match (risk, verdict) {
        (_, Verdict::Detected) | (Risk::Executable, _) => "blocked",
        (Risk::Archive, _) => "held",
        (_, Verdict::NoThreatReported) => "allowed",
        _ => "held",
    }
}

pub(super) async fn scan_and_publish(
    staged: &Path,
    target: &Path,
    size: u64,
    sha256: [u8; 32],
) -> std::io::Result<Value> {
    checked_publish(staged, target, size, Some(sha256), |path| scan(path))
        .await
        .map(|(receipt, _)| receipt)
}

pub(super) async fn scan_download(
    staged: &Path,
    target: &Path,
    size: u64,
) -> std::io::Result<(Value, Option<FileSnapshot>)> {
    checked_publish(staged, target, size, None, |path| scan(path)).await
}

async fn checked_publish<'a, F, S>(
    staged: &'a Path,
    target: &Path,
    size: u64,
    sha256: Option<[u8; 32]>,
    scanner: S,
) -> std::io::Result<(Value, Option<FileSnapshot>)>
where
    S: FnOnce(&'a Path) -> F,
    F: std::future::Future<Output = Verdict>,
{
    let parent = target
        .parent()
        .ok_or_else(|| std::io::Error::other("Missing destination directory"))?;
    let staged_dir = staged
        .parent()
        .ok_or_else(|| std::io::Error::other("Missing staging directory"))?;
    if (staged_dir != parent && staged_dir.parent() != Some(parent))
        || !fs::symlink_metadata(staged)
            .is_ok_and(|meta| meta.is_file() && !crate::season_audit::is_link(&meta))
    {
        return Err(std::io::Error::other("Unsafe download staging path"));
    }
    crate::season_audit::path_within_root(staged_dir).map_err(std::io::Error::other)?;
    let file = lock_read(staged)?;
    let snapshot = FileSnapshot::from_file(&file)?;
    if !snapshot.matches(&file, size) {
        return Err(std::io::Error::other("Staged download identity changed"));
    }
    let mut reader = file.try_clone()?;
    let (header, count) = tokio::task::spawn_blocking(move || {
        let mut header = [0; 64];
        reader.seek(SeekFrom::Start(0))?;
        let count = reader.read(&mut header)?;
        let Some(sha256) = sha256 else {
            return Ok((header, count));
        };
        let mut digest = Sha256::new();
        digest.update(&header[..count]);
        let mut chunk = vec![0; 256 * 1024];
        loop {
            let read = reader.read(&mut chunk)?;
            if read == 0 {
                break;
            }
            digest.update(&chunk[..read]);
        }
        let actual: [u8; 32] = digest.finalize().into();
        if actual != sha256 {
            return Err(std::io::Error::other(
                "Staged download differs from the received bytes",
            ));
        }
        Ok((header, count))
    })
    .await
    .map_err(std::io::Error::other)??;
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let risk = classify(name, &header[..count]);
    let started = Instant::now();
    let verdict = scanner(staged).await;
    let outcome = publication(risk, verdict);
    let mut receipt = json!({"engine":"microsoft_defender","verdict":verdict.label(),
        "file_class":risk.label(),"policy":outcome,"elapsed_ms":started.elapsed().as_millis() as u64});
    if outcome == "allowed" {
        // Keep the same file open with write and delete sharing denied from the
        // scan through publication. Adding a hard link cannot replace a target.
        if !snapshot.matches(&file, size) {
            return Err(std::io::Error::other(
                "Staged download changed during scanning",
            ));
        }
        crate::season_audit::path_within_root(parent).map_err(std::io::Error::other)?;
        fs::hard_link(staged, target)?;
        let published: File = lock_read(target)?;
        if !snapshot.matches(&published, size) {
            return Err(std::io::Error::other(
                "Published path does not identify the scanned file",
            ));
        }
        receipt["published_identity_verified"] = json!(true);
        return Ok((receipt, Some(snapshot)));
    }
    Ok((receipt, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inconclusive_is_never_clean_and_executables_never_publish() {
        let path = Path::new(r"C:\fixture\staged");
        let clean = b"Scan starting...\r\nScan finished.\r\nScanning C:\\fixture\\staged found no threats.\r\n";
        assert_eq!(interpret(Some(0), clean, path), Verdict::NoThreatReported);
        assert_eq!(interpret(Some(2), clean, path), Verdict::Inconclusive);
        assert_eq!(
            interpret(Some(0), b"Scan finished.", path),
            Verdict::Inconclusive
        );
        assert_eq!(
            interpret(Some(2), b"Threat detected: fixture", path),
            Verdict::Detected
        );
        assert_eq!(classify("video.mkv", b"MZfixture"), Risk::Executable);
        assert_eq!(classify("movie.MKV.Js . ", b""), Risk::Executable);
        assert_eq!(
            publication(Risk::Executable, Verdict::NoThreatReported),
            "blocked"
        );
        assert_eq!(
            publication(Risk::Archive, Verdict::NoThreatReported),
            "held"
        );
        assert_eq!(
            publication(Risk::MediaContainer, Verdict::Detected),
            "blocked"
        );
        assert_eq!(publication(Risk::MediaContainer, Verdict::TimedOut), "held");
        assert_eq!(
            publication(Risk::Unclassified, Verdict::Unavailable),
            "held"
        );
    }

    #[tokio::test]
    async fn only_permitted_scanned_bytes_are_published_without_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let staged = directory.path().join("staged.tmp");
        let final_path = directory.path().join("track.flac");
        let data = b"fLaC controlled classification fixture";
        let digest: [u8; 32] = Sha256::digest(data).into();
        fs::write(&staged, data).unwrap();
        assert!(
            checked_publish(
                &staged,
                &final_path,
                data.len() as u64,
                Some([0; 32]),
                |_| async { panic!("The scanner must not receive mismatched bytes") }
            )
            .await
            .is_err()
        );
        assert!(!final_path.exists());
        for verdict in [Verdict::Detected, Verdict::Unavailable, Verdict::TimedOut] {
            let result = checked_publish(
                &staged,
                &final_path,
                data.len() as u64,
                Some(digest),
                |_| async { verdict },
            )
            .await
            .unwrap();
            assert_ne!(result.0["policy"], "allowed");
            assert!(!final_path.exists());
        }
        let result = checked_publish(
            &staged,
            &final_path,
            data.len() as u64,
            Some(digest),
            |path| async move {
                assert_eq!(fs::read(path).unwrap(), data);
                assert!(fs::OpenOptions::new().write(true).open(path).is_err());
                Verdict::NoThreatReported
            },
        )
        .await
        .unwrap();
        assert_eq!(result.0["published_identity_verified"], true);
        assert_eq!(fs::read(&final_path).unwrap(), data);
        assert!(
            checked_publish(
                &staged,
                &final_path,
                data.len() as u64,
                Some(digest),
                |_| async { Verdict::NoThreatReported }
            )
            .await
            .is_err()
        );
        assert_eq!(fs::read(&final_path).unwrap(), data);
    }
}
