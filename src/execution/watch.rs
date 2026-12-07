//! Detached verification of a single acknowledged local aria2 submission.
mod postprocessing;
use super::aria2_completion::{self, FileSnapshot, control_missing, lock_read};
use super::{ExecutionBridge, local_job, status, storage, windows_process::DownloadProcess};
use postprocessing::Postprocessing;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

const OPERATION: &str = "download_watch";
const MAX_DOWNLOAD_BYTES: u64 = 16 * 1024_u64.pow(4);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Watch {
    download_job_id: String,
    target_path: PathBuf,
    resolved_target: PathBuf,
    expected_size_bytes: u64,
    expected_sha256: Option<String>,
    timeout_seconds: u64,
    deadline_at: f64,
    #[serde(default)]
    postprocessing: Postprocessing,
}

struct Submission {
    process: Option<(u32, u64)>,
    proof: Option<(PathBuf, u32)>,
}

pub(super) fn validate_plan(
    args: &Map<String, Value>,
    bridge: &ExecutionBridge,
    ffprobe: &Path,
) -> Result<(), String> {
    Watch::from_args(args, bridge, ffprobe).map(|_| ())
}

impl Watch {
    fn from_args(
        args: &Map<String, Value>,
        bridge: &ExecutionBridge,
        ffprobe: &Path,
    ) -> Result<Self, String> {
        if args.keys().any(|key| {
            !matches!(
                key.as_str(),
                "download_job_id"
                    | "target_path"
                    | "expected_size_bytes"
                    | "expected_sha256"
                    | "timeout_seconds"
                    | "embedded_reference"
                    | "sync_jobs"
                    | "mux_request"
                    | "allow_unverified_mux"
            )
        }) {
            return Err("Missing or unknown operation fields".into());
        }
        let download_job_id = args
            .get("download_job_id")
            .and_then(Value::as_str)
            .filter(|id| job_id(id))
            .ok_or("download_job_id must identify a submitted download")?
            .to_owned();
        let target_path = args
            .get("target_path")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute() && path.parent().is_some_and(Path::is_dir))
            .ok_or("target_path must be absolute in an existing download directory")?;
        let expected_size_bytes = args
            .get("expected_size_bytes")
            .and_then(Value::as_u64)
            .filter(|size| (1..=MAX_DOWNLOAD_BYTES).contains(size))
            .ok_or("Supply the exact selected file expected_size_bytes")?;
        let expected_sha256 = match args.get("expected_sha256") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_str()
                    .filter(|hash| sha256_text(hash))
                    .ok_or("Invalid expected_sha256")?
                    .to_ascii_lowercase(),
            ),
        };
        let timeout_seconds = args
            .get("timeout_seconds")
            .map_or(Some(3600), Value::as_u64)
            .filter(|seconds| (1..=86400).contains(seconds))
            .ok_or("timeout_seconds must be 1..86400 for the entire watcher job")?;
        let resolved_target = resolve(&target_path)?;
        let postprocessing = Postprocessing::parse(args, &resolved_target, bridge, ffprobe)?;
        Ok(Self {
            download_job_id,
            target_path,
            resolved_target,
            expected_size_bytes,
            expected_sha256,
            timeout_seconds,
            deadline_at: now() + timeout_seconds as f64,
            postprocessing,
        })
    }

    fn check_submission(&self, config: &Path) -> Result<Submission, String> {
        let record = local_job::read_record(&receipt_path(config, &self.download_job_id))?
            .unwrap_or_default();
        let result = record.get("result").cloned().unwrap_or(Value::Null);
        if record.get("operation").and_then(Value::as_str) != Some("download")
            || !matches!(result["state"].as_str(), Some("submitted" | "partial"))
        {
            return Err(
                "Watcher requires an acknowledged local download, not cloud preparation".into(),
            );
        }
        let mut matching = result["submissions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|submission| {
                submission["state"] == "submitted"
                    && submission["client"]
                        .as_str()
                        .is_some_and(|value| value.eq_ignore_ascii_case("aria2"))
                    && submission["target_path"]
                        .as_str()
                        .and_then(|path| resolve(Path::new(path)).ok())
                        .as_ref()
                        == Some(&self.resolved_target)
            });
        let submission = matching.next();
        if submission.is_none() || matching.next().is_some() {
            return Err("target_path must match exactly one recorded aria2 submission; legacy receipts need a new download submission".into());
        }
        let submission = submission.expect("matched one submission");
        let pid = submission["process_id"]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok());
        let proof = match submission.get("completion_proof_id") {
            None => None,
            Some(id) => {
                let path = id
                    .as_str()
                    .and_then(|id| aria2_completion::record_path(config, id))
                    .ok_or("Invalid download completion proof identifier")?;
                Some((
                    path,
                    pid.ok_or("Download completion proof has no process ID")?,
                ))
            }
        };
        let process = submission["process_creation_filetime"]
            .as_str()
            .and_then(|created| created.parse().ok())
            .and_then(|created| pid.map(|pid| (pid, created)));
        Ok(Submission { process, proof })
    }

    fn claim(&self, folder: &Path) -> PathBuf {
        // Use the same resolved spelling as Path.resolve() and the same digest
        // as the Python scheduler for overlapping clients.
        let identity = format!(
            "{}\0{}",
            self.download_job_id,
            storage::display_path(&self.resolved_target)
        );
        folder.join(format!("{:x}.claim", Sha256::digest(identity.as_bytes())))
    }
}

pub(super) async fn start(
    arguments: Value,
    bridge: ExecutionBridge,
    ffprobe: PathBuf,
    profile: Option<PathBuf>,
    cancel: CancellationToken,
) -> Value {
    tokio::task::spawn_blocking(move || {
        if cancel.is_cancelled() {
            return json!({"state":"cancelled"});
        }
        let config = match profile.or_else(status::config_directory) {
            Some(config) => config,
            None => {
                return local_job::failure(
                    OPERATION,
                    "OSError",
                    "Could not resolve the local configuration directory",
                );
            }
        };
        let plan = arguments
            .as_object()
            .ok_or("Arguments must be an object".to_owned())
            .and_then(|args| Watch::from_args(args, &bridge, &ffprobe))
            .and_then(|plan| {
                plan.check_submission(&config)?;
                Ok(plan)
            });
        match plan.and_then(|plan| schedule(&config, &plan, &cancel)) {
            Ok(mut result) => {
                result["schema_version"] = json!(1);
                result["operation"] = json!(OPERATION);
                result
            }
            Err(message) => local_job::failure(OPERATION, "ValueError", &message),
        }
    })
    .await
    .unwrap_or_else(|_| local_job::failure(OPERATION, "OSError", "Local watcher scheduler failed"))
}

fn schedule(config: &Path, plan: &Watch, cancel: &CancellationToken) -> Result<Value, String> {
    let folder = config.join("torrentx-watch");
    fs::create_dir_all(&folder).map_err(|_| "Could not create watcher queue")?;
    let config = fs::canonicalize(config).map_err(|_| "Could not resolve watcher configuration")?;
    if cancel.is_cancelled() {
        return Ok(json!({"state":"cancelled"}));
    }
    let id = local_job::next_job_id();
    let claim = plan.claim(&folder);
    let manifest = folder.join(format!("{id}.native.json"));
    let mut handle = match OpenOptions::new().write(true).create_new(true).open(&claim) {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let existing = read_claim(&claim).ok_or("Watcher claim is being written or unavailable; read existing status before retrying")?;
            let result = json!({"state":"already_scheduled","watch_job_id":existing,"download_job_id":plan.download_job_id,"job_id":id});
            publish(&config, &id, &result)?;
            return Ok(result);
        }
        Err(_) => return Err("Could not claim the selected watcher job".into()),
    };
    if handle.write_all(id.as_bytes()).is_err() {
        drop(handle);
        let _ = fs::remove_file(&claim);
        return Err("Could not save watcher claim".into());
    }
    drop(handle);
    let scheduled = json!({"state":"scheduled","job_id":id,"download_job_id":plan.download_job_id,
        "target_path":plan.target_path,"deadline_at":plan.deadline_at,"completion_confirmed":false,
        "postprocessing_requested":plan.postprocessing.requested()});
    let launch = (|| {
        let payload =
            serde_json::to_value(plan).map_err(|_| "Could not encode local watcher manifest")?;
        local_job::write_record(&manifest, &payload)
            .map_err(|_| "Could not save local watcher manifest")?;
        publish(&config, &id, &scheduled)?;
        let exe =
            std::env::current_exe().map_err(|_| "Could not locate native watcher executable")?;
        let child = Command::new(exe)
            .args(["watch-worker", &id])
            .env("TORRENTX_CONFIG_DIR", &config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Independent from the MCP's console and stdio. No launcher or interpreter.
            .creation_flags(0x00000008 | 0x00000200)
            .spawn()
            .map_err(|_| "Background worker was not acknowledged; no retry performed")?;
        Ok::<_, String>(child.id())
    })();
    let mut reply = scheduled;
    match launch {
        Ok(pid) => reply["worker_pid"] = json!(pid),
        Err(message) => {
            cleanup(&claim, &manifest, &id);
            reply["state"] = json!("failed");
            reply["error"] = json!({"code":"watch_launch_failed","message":message});
            let _ = publish(&config, &id, &reply);
        }
    }
    Ok(reply)
}

pub async fn run_worker(id: &str) -> Result<(), String> {
    if !job_id(id) {
        return Err("Invalid watcher job ID".into());
    }
    let config = status::config_directory().ok_or("Could not resolve watcher configuration")?;
    let folder = config.join("torrentx-watch");
    let manifest = folder.join(format!("{id}.native.json"));
    let Some(_guard) = storage::acquire(
        &folder.join(format!("{id}.native.worker.lock")),
        &CancellationToken::new(),
    )?
    else {
        return Err("Watcher lock unavailable".into());
    };
    let Some(record) = local_job::read_record(&manifest)? else {
        return Ok(());
    };
    let plan: Watch =
        serde_json::from_value(Value::Object(record)).map_err(|_| "Invalid watcher manifest")?;
    if !job_id(&plan.download_job_id)
        || !plan.target_path.is_absolute()
        || !plan.resolved_target.is_absolute()
        || !(1..=MAX_DOWNLOAD_BYTES).contains(&plan.expected_size_bytes)
        || !(1..=86400).contains(&plan.timeout_seconds)
        || !plan.deadline_at.is_finite()
        || plan
            .expected_sha256
            .as_ref()
            .is_some_and(|hash| !sha256_text(hash))
    {
        return Err("Invalid watcher manifest".into());
    }
    let claim = plan.claim(&folder);
    if read_claim(&claim).as_deref() != Some(id) {
        return Err("Watcher no longer owns the selected download claim".into());
    }
    // Recheck the submitted target in the detached process before reading it.
    let mut result = json!({"job_id":id,"download_job_id":plan.download_job_id,
        "worker_pid":std::process::id(),"target_path":plan.target_path,"deadline_at":plan.deadline_at,
        "completion_confirmed":false,"originals_preserved":true});
    let wait =
        Duration::from_secs_f64((plan.deadline_at - now()).clamp(0.0, plan.timeout_seconds as f64));
    let deadline = Instant::now() + wait;
    let outcome = (|| {
        let submission = plan.check_submission(&config)?;
        update(&config, id, &mut result, "waiting_download")?;
        let process = submission.process.and_then(|(pid, created)| {
            let process = DownloadProcess::open(pid).ok()?;
            (process.creation_time().ok()? == created).then_some(process)
        });
        let verified = verify(&plan, deadline, process.as_ref(), submission.proof.as_ref())?;
        result["completion_confirmed"] = json!(true);
        result["integrity_verified"] = json!(plan.expected_sha256.is_some());
        result["completion_basis"] = json!(
            "Exact selected size, absent aria2 control file and stable file; optional SHA256"
        );
        if submission.proof.is_some() {
            result["completion_evidence"] = json!("durable_aria2_success");
        } else if process.is_some() && plan.expected_sha256.is_none() {
            result["completion_evidence"] = json!("aria2_successful_exit");
        }
        result["sync_results"] = json!([]);
        Ok::<_, String>(verified)
    })();
    let outcome = match outcome {
        Ok(_verified_file) if plan.postprocessing.requested() => {
            async {
                update(&config, id, &mut result, "download_completed")?;
                plan.postprocessing.validate(&plan.resolved_target)?;
                plan.postprocessing
                    .run(&config, id, &plan.resolved_target, deadline, &mut result)
                    .await
            }
            .await
        }
        Ok(_) => Ok("completed".to_owned()),
        Err(message) => Err(message),
    };
    let state = match outcome {
        Ok(state) => state,
        Err(message) => {
            result["error"] = json!({"code":"watch_failed","message":message});
            "failed".to_owned()
        }
    };
    // Keep the claim if the final result could not be saved. A fresh job must
    // not hide an unknown terminal state.
    update(&config, id, &mut result, &state)?;
    cleanup(&claim, &manifest, id);
    Ok(())
}

fn verify(
    plan: &Watch,
    deadline: Instant,
    process: Option<&DownloadProcess>,
    proof: Option<&(PathBuf, u32)>,
) -> Result<File, String> {
    // Legacy receipts can still prove stability with the original window.
    let process = process.filter(|_| proof.is_none() && plan.expected_sha256.is_none());
    let interval = if plan.expected_sha256.is_some() || process.is_some() || proof.is_some() {
        Duration::from_millis(100)
    } else {
        Duration::from_secs(1)
    };
    let mut previous = None;
    let mut stable = 0;
    let mut exited = false;
    let mut completed_file: Option<FileSnapshot> = None;
    let (confirmed, mut verified) = loop {
        if Instant::now() >= deadline {
            return Err("Download watcher deadline expired; no postprocessing".into());
        }
        if let Some((path, pid)) = proof.filter(|_| !exited) {
            if let Some(record) = aria2_completion::read(path)? {
                match record["state"].as_str() {
                    Some("completed") => {
                        let target = record["target_path"]
                            .as_str()
                            .and_then(|value| resolve(Path::new(value)).ok());
                        if record["process_id"].as_u64() != Some(u64::from(*pid))
                            || target.as_ref() != Some(&plan.resolved_target)
                        {
                            return Err(
                                "Download completion proof does not match the submission".into()
                            );
                        }
                        completed_file = Some(
                            serde_json::from_value(record["file"].clone())
                                .map_err(|_| "Invalid download completion proof file identity")?,
                        );
                        exited = true;
                    }
                    Some("starting" | "running" | "scanning") => (),
                    Some("protection_failed") => {
                        return Err("Download protection stopped publication; no postprocessing".into());
                    }
                    Some("failed" | "launch_failed") => {
                        return Err("aria2 exited unsuccessfully; no postprocessing".into());
                    }
                    _ => return Err("Could not verify the completed aria2 file".into()),
                }
            }
            if !exited {
                thread::sleep(interval.min(deadline.saturating_duration_since(Instant::now())));
                continue;
            }
        }
        if let Some(process) = process.filter(|_| !exited) {
            match process
                .exit_code()
                .map_err(|_| "Could not confirm the aria2 exit code")?
            {
                None => {
                    thread::sleep(interval.min(deadline.saturating_duration_since(Instant::now())));
                    continue;
                }
                Some(0) => exited = true,
                Some(_) => return Err("aria2 exited unsuccessfully; no postprocessing".into()),
            }
        }
        if control_missing(&plan.resolved_target)
            && let Ok(info) = fs::metadata(&plan.resolved_target)
            && info.is_file()
        {
            let snapshot = (
                info.len(),
                info.modified()
                    .map_err(|_| "Could not read downloaded file modification time")?,
            );
            if snapshot.0 > plan.expected_size_bytes {
                return Err("Downloaded file exceeds the selected size; no postprocessing".into());
            }
            stable = if previous.as_ref() == Some(&snapshot) {
                stable + 1
            } else {
                0
            };
            previous = Some(snapshot);
            if snapshot.0 == plan.expected_size_bytes && (exited || stable >= 2) {
                // Windows refuses this open while an existing handle can write
                // or delete. Keep the handle through any postprocessing.
                match lock_read(&plan.resolved_target) {
                    Ok(file) if control_missing(&plan.resolved_target) => {
                        if completed_file.as_ref().is_some_and(|snapshot| {
                            !snapshot.matches(&file, plan.expected_size_bytes)
                        }) {
                            return Err(
                                "Downloaded file changed after aria2 recorded completion".into()
                            );
                        }
                        break (snapshot, file);
                    }
                    Ok(_) => (),
                    Err(error) if matches!(error.raw_os_error(), Some(32 | 33 | 2 | 3)) => (),
                    Err(_) => return Err("Could not lock downloaded file for verification".into()),
                }
                stable = 0;
                previous = None;
            }
        } else {
            stable = 0;
            previous = None;
        }
        thread::sleep(interval.min(deadline.saturating_duration_since(Instant::now())));
    };
    if let Some(expected) = &plan.expected_sha256 {
        let mut digest = Sha256::new();
        let mut remaining = plan.expected_size_bytes;
        let mut chunk = vec![0; 1024 * 1024];
        while remaining > 0 {
            if Instant::now() >= deadline {
                return Err("Watcher deadline expired during integrity check".into());
            }
            let count = remaining.min(chunk.len() as u64) as usize;
            verified
                .read_exact(&mut chunk[..count])
                .map_err(|_| "Downloaded file changed during integrity check")?;
            digest.update(&chunk[..count]);
            remaining -= count as u64;
        }
        if !format!("{:x}", digest.finalize()).eq_ignore_ascii_case(expected) {
            return Err("Downloaded SHA256 does not match selected content".into());
        }
    }
    let current =
        fs::metadata(&plan.resolved_target).map_err(|_| "Could not recheck downloaded file")?;
    if Instant::now() >= deadline
        || !control_missing(&plan.resolved_target)
        || resolve(&plan.target_path)? != plan.resolved_target
        || current.len() != confirmed.0
        || current.modified().ok() != Some(confirmed.1)
    {
        return Err("Downloaded file no longer matches the completion check".into());
    }
    Ok(verified)
}

fn receipt_path(config: &Path, id: &str) -> PathBuf {
    config.join("torrentx-execution").join(format!("{id}.json"))
}

fn publish(config: &Path, id: &str, result: &Value) -> Result<(), String> {
    let path = receipt_path(config, id);
    let record = json!({"operation":OPERATION,"result":result});
    for attempt in 0..20 {
        match local_job::write_record(&path, &record) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied && attempt < 19 => {
                thread::sleep(Duration::from_millis(50))
            }
            Err(_) => break,
        }
    }
    Err("Could not save watcher status".into())
}

fn update(config: &Path, id: &str, result: &mut Value, state: &str) -> Result<(), String> {
    result["state"] = json!(state);
    result["updated_at"] = json!(now());
    publish(config, id, result)
}

fn read_claim(path: &Path) -> Option<String> {
    let mut value = String::new();
    File::open(path)
        .ok()?
        .take(33)
        .read_to_string(&mut value)
        .ok()?;
    job_id(&value).then_some(value)
}

fn cleanup(claim: &Path, manifest: &Path, id: &str) {
    if read_claim(claim).as_deref() == Some(id) {
        let _ = fs::remove_file(claim);
    }
    let _ = fs::remove_file(manifest);
}

fn resolve(path: &Path) -> Result<PathBuf, String> {
    match fs::canonicalize(path) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or("Missing download parent directory")?;
            let leaf = path.file_name().ok_or("Missing download file name")?;
            let parent = fs::canonicalize(parent)
                .map_err(|_| "Could not resolve download parent directory")?;
            Ok(parent.join(leaf))
        }
        Err(_) => Err("Could not resolve selected download file".into()),
    }
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn job_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|c| matches!(c,b'0'..=b'9'|b'a'..=b'f'))
}

fn sha256_text(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|c| c.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_preflights_the_shared_reference_before_any_download_processing() {
        let root = tempfile::tempdir().unwrap();
        let path = |name: &str| root.path().join(name);
        let target = path("episode.mkv");
        let candidate = path("candidate.srt");
        fs::write(&candidate, "fixture subtitle").unwrap();
        let bridge = ExecutionBridge {
            python: path("python.exe"),
            skill_directory: root.path().to_owned(),
        };
        let args = json!({
            "embedded_reference":{"tagged_language":"en","output_path":path("reference.srt")},
            "sync_jobs":[{"subtitle_path":candidate,"output_path":path("synchronized.srt")}]
        });
        let parse = |value: &Value| Postprocessing::parse(
            value.as_object().unwrap(), &target, &bridge, &path("ffprobe.exe"),
        );
        assert!(parse(&args).unwrap().requested());
        let mut equivalent = args.clone();
        equivalent["embedded_reference"]["tagged_language"] = json!("eng");
        assert!(parse(&equivalent).unwrap().requested());
        equivalent["embedded_reference"]["stream_index"] = json!(0);
        assert!(parse(&equivalent).is_err());
        let mut repeated = args.clone();
        repeated["sync_jobs"][0]["reference_subtitle_path"] = json!(path("reference.srt"));
        assert!(parse(&repeated).unwrap().requested());
        repeated["sync_jobs"][0]["reference_subtitle_path"] = json!(path("other.srt"));
        assert!(parse(&repeated).is_err());
        let mut conflicting = args.clone();
        conflicting["sync_jobs"][0]["reference_stream"] = json!("s:0");
        assert!(parse(&conflicting).is_err());
        conflicting = args.clone();
        conflicting["sync_jobs"][0]["output_path"] = json!(path("reference.srt"));
        assert!(parse(&conflicting).is_err());
        fs::write(path("reference.srt"), "existing reference").unwrap();
        assert!(parse(&args).is_err());
        assert_eq!(fs::read_to_string(path("reference.srt")).unwrap(), "existing reference");
    }

    #[test]
    fn digest_does_not_bypass_aria2_marker_or_a_writer() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("video.mkv");
        let bytes = b"exact selected bytes";
        fs::write(&path, bytes).unwrap();
        let plan = Watch {
            download_job_id: "a".repeat(32),
            target_path: path.clone(),
            resolved_target: resolve(&path).unwrap(),
            expected_size_bytes: bytes.len() as u64,
            expected_sha256: Some(format!("{:x}", Sha256::digest(bytes))),
            timeout_seconds: 5,
            deadline_at: now() + 5.0,
            postprocessing: Postprocessing::default(),
        };
        let marker = path.with_file_name("video.mkv.aria2");
        fs::write(&marker, b"in progress").unwrap();
        let deadline = || Instant::now() + Duration::from_millis(400);
        assert!(verify(&plan, deadline(), None, None).is_err());
        fs::remove_file(&marker).unwrap();
        let writer = OpenOptions::new().write(true).open(&path).unwrap();
        assert!(verify(&plan, deadline(), None, None).is_err());
        drop(writer);
        let locked = verify(&plan, Instant::now() + Duration::from_secs(2), None, None).unwrap();
        assert!(OpenOptions::new().write(true).open(&path).is_err());
        drop(locked);
        assert!(OpenOptions::new().write(true).open(&path).is_ok());
    }

    #[test]
    fn no_digest_waits_for_the_observed_downloader_and_rejects_its_failure() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("video.mkv");
        fs::write(&path, b"full size").unwrap();
        let plan = Watch {
            download_job_id: "b".repeat(32),
            resolved_target: resolve(&path).unwrap(),
            target_path: path,
            expected_size_bytes: 9,
            expected_sha256: None,
            timeout_seconds: 5,
            deadline_at: now() + 5.0,
            postprocessing: Postprocessing::default(),
        };
        let mut child = Command::new("cmd.exe")
            .args(["/D", "/Q", "/C", "set /p line= & exit /b 7"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let process = DownloadProcess::open(child.id()).unwrap();
        let blocked = verify(
            &plan,
            Instant::now() + Duration::from_millis(250),
            Some(&process),
            None,
        );
        drop(child.stdin.take());
        assert_eq!(child.wait().unwrap().code(), Some(7));
        assert!(blocked.unwrap_err().contains("deadline"));
        let failed = verify(
            &plan,
            Instant::now() + Duration::from_secs(1),
            Some(&process),
            None,
        );
        assert!(failed.unwrap_err().contains("exited unsuccessfully"));
    }
}
