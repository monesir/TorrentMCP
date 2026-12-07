//! Read durable local job results without starting an interpreter.
//! Provider-preparation states refresh through the read-only native manifest path.
use serde_json::{Map, Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

const MAX_RECORD_BYTES: u64 = 8 * 1024 * 1024;
pub(super) const MAX_WAIT_MS: u64 = 20_000;
const RECEIPT_POLL_INTERVAL: Duration = Duration::from_millis(100);

pub(super) fn take_wait_ms(fields: &mut Map<String, Value>) -> Result<u64, &'static str> {
    fields.remove("wait_ms").map_or(Ok(0), |value| {
        value.as_u64().filter(|ms| *ms <= MAX_WAIT_MS).ok_or("wait_ms must be 0..20000")
    })
}

pub(super) fn config_directory() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("TORRENTX_CONFIG_DIR") {
        return Some(path.into());
    }
    std::env::home_dir().map(|home| home.join(".gemini/config"))
}

pub(super) async fn read(
    arguments: &Map<String, Value>,
    profile: Option<&Path>,
    cancel: CancellationToken,
) -> Value {
    let directory = profile.map(Path::to_path_buf).or_else(config_directory);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => json!({"state":"cancelled"}),
        result = tokio::time::timeout(Duration::from_secs(120), read_in(directory.as_deref(), arguments)) =>
            result.unwrap_or_else(|_| json!({"schema_version":1,"state":"executor_timeout","side_effects_unknown":true})),
    }
}

pub(super) async fn wait_for_receipt(
    arguments: &Map<String, Value>,
    profile: Option<&Path>,
    wait_ms: u64,
    cancel: CancellationToken,
) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
    let mut latest = read(arguments, profile, cancel.clone()).await;
    while wait_ms > 0 && is_locally_monitored_pending(&latest) {
        let next_poll = (tokio::time::Instant::now() + RECEIPT_POLL_INTERVAL).min(deadline);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return json!({"state":"cancelled","job_id":latest["job_id"]}),
            _ = tokio::time::sleep_until(deadline) => break,
            _ = tokio::time::sleep_until(next_poll) => {}
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return json!({"state":"cancelled","job_id":latest["job_id"]}),
            _ = tokio::time::sleep_until(deadline) => break,
            value = read(arguments, profile, cancel.clone()) => latest = value,
        }
    }
    latest
}

fn is_locally_monitored_pending(receipt: &Value) -> bool {
    match receipt["state"].as_str() {
        Some("starting" | "scheduled" | "running") => true,
        Some("waiting_download" | "download_completed" | "extracting_reference" | "synchronizing" | "muxing") =>
            receipt["download_job_id"].as_str().is_some(),
        Some("waiting_provider") => receipt["remote_auto_wait"] == true,
        Some("downloading" | "scanning_download") => receipt["monitoring"] == "torrent_worker",
        Some("submitted" | "partial") => matches!(
            receipt["download_progress"]["state"].as_str(),
            Some("submitted" | "downloading")
        ),
        _ => false,
    }
}

pub(super) fn requires_remote_poll(receipt: &Value) -> bool {
    receipt.get("remote_host").is_some()
        && matches!(receipt["state"].as_str(), Some("submitted" | "submission_unknown" | "downloading"))
}

fn failed(code: &str, message: &str) -> Value {
    super::local_job::failure("status", code, message)
}

async fn read_in(directory: Option<&Path>, arguments: &Map<String, Value>) -> Value {
    let compact = match arguments.get("view").map(Value::as_str) {
        None | Some(Some("compact")) => true,
        Some(Some("full")) => false,
        _ => return failed("ValueError", "view must be compact or full"),
    };
    let id = match arguments.get("job_id").filter(|_| {
        arguments
            .keys()
            .all(|key| matches!(key.as_str(), "job_id" | "view"))
    }) {
        None => return failed("ValueError", "Missing or unknown operation fields"),
        Some(value) => match value.as_str().filter(|id| !id.trim().is_empty()) {
            None => return failed("ValueError", "job_id must be a nonempty string"),
            Some(id)
                if id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
            {
                id
            }
            Some(_) => return failed("ValueError", "Invalid job_id"),
        },
    };
    let Some(directory) = directory else {
        return failed("RuntimeError", "RuntimeError");
    };
    let path = directory
        .join("torrentx-execution")
        .join(format!("{id}.json"));
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return failed("ValueError", "Unknown job_id");
        }
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            return failed("PermissionError", "PermissionError");
        }
        Err(_) => return failed("OSError", "OSError"),
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .is_err()
    {
        return failed("OSError", "OSError");
    }
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return failed(
            "record_too_large",
            "Execution record exceeds its byte limit",
        );
    }
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    let Ok(text) = std::str::from_utf8(bytes) else {
        return failed("UnicodeDecodeError", "Execution record is not valid UTF-8");
    };
    let Ok(record) = serde_json::from_str::<Value>(text) else {
        return failed("JSONDecodeError", "Execution record is not valid JSON");
    };
    if !record.is_object() {
        return failed("TypeError", "TypeError");
    }
    let mut result = match record.get("result") {
        None => return failed("KeyError", "KeyError"),
        Some(value) => match value.as_object() {
            None => return failed("AttributeError", "AttributeError"),
            Some(object) => object.clone(),
        },
    };
    let Some(state) = result.get("state").and_then(Value::as_str) else {
        return super::failure(
            "executor_protocol_failed",
            "Local executor returned no valid JSON result; check installed skill dependencies",
        );
    };
    if result.get("remote_auto_wait").and_then(Value::as_bool) != Some(true)
        && matches!(
        state,
        "waiting_provider" | "needs_selection" | "provider_ready" | "cache_miss"
    ) && let Some(transfer_id) = result
        .get("transfer_id")
        .filter(|value| !value.is_null() && value.as_str() != Some(""))
    {
        let service = result
            .get("service")
            .map_or(Some("realdebrid"), Value::as_str);
        let mut refreshed = match (service, transfer_id.as_str()) {
            (Some(service), Some(transfer_id)) => {
                super::provider_files::refresh(directory, service, transfer_id).await
            }
            _ => {
                json!({"state":"failed","error":{"code":"ValueError","message":"Invalid provider identity in stored job"}})
            }
        };
        if refreshed["error"].is_null() {
            refreshed["job_id"] = json!(id);
        }
        refreshed["schema_version"] = json!(1);
        refreshed["operation"] = json!("status");
        return refreshed;
    }
    #[cfg(windows)]
    if record["operation"] == "download"
        && result.get("remote_host").is_none()
        && matches!(state, "submitted" | "partial")
        && let Some(proof) = result.get("submissions").and_then(Value::as_array)
        && proof
            .iter()
            .any(|item| item.get("completion_proof_id").is_some())
    {
        let verified_target = match proof.as_slice() {
            [submission] => submission.get("target_path").cloned(),
            _ => None,
        };
        let profile = directory.to_path_buf();
        let submissions = proof.clone();
        let not_submitted = result
            .get("remaining_submissions")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if let Ok(progress) = tokio::task::spawn_blocking(move || {
            download_progress(&profile, &submissions, not_submitted)
        })
        .await
        {
            let completed = progress["state"] == "completed";
            if completed {
                let submission_state = json!(state);
                result.insert("submission_state".into(), submission_state);
                result.insert("state".into(), json!("completed"));
                if let Some(target) = verified_target {
                    result.insert("target_path".into(), target);
                }
            } else if progress["state"] == "download_failed" {
                result.insert("state".into(), json!("failed"));
                result.insert("error".into(), json!({"code":"download_failed",
                    "message":"A download did not complete or pass publication checks. See download_progress."}));
            }
            result.insert("completion_confirmed".into(), json!(completed));
            result.insert("download_progress".into(), progress);
        }
    }
    // Every read reopens the atomic result file: a watcher can replace a
    // scheduled/running receipt with completion while this MCP stays alive.
    result.insert("job_id".into(), json!(id));
    result.entry("schema_version").or_insert(json!(1));
    result.entry("operation").or_insert(json!("status"));
    let mut receipt = Value::Object(result);
    if compact
        && receipt["remote_host"].is_string()
        && matches!(
            receipt["state"].as_str(),
            Some("submitted" | "downloading" | "completed")
        )
        && let Some(path) = record["remote_selected_path"].as_str()
    {
        super::direct_download::project_selected_provider_file(path, &mut receipt);
    }
    receipt
}

#[cfg(windows)]
fn download_progress(profile: &Path, submissions: &[Value], not_submitted: u64) -> Value {
    use super::aria2_completion::{self, FileSnapshot};

    let mut completed = 0;
    let mut failed = 0;
    let mut downloading = 0;
    let mut protection = Vec::new();
    for item in submissions {
        if item["state"] == "failed" {
            failed += 1;
            continue;
        }
        if item["state"] != "submitted"
            || !item["client"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("aria2"))
        {
            continue;
        }
        let Some(target) = item["target_path"]
            .as_str()
            .map(Path::new)
            .filter(|p| p.is_absolute())
        else {
            continue;
        };
        let Some(pid) = item["process_id"].as_u64() else {
            continue;
        };
        let Some(path) = item["completion_proof_id"]
            .as_str()
            .and_then(|id| aria2_completion::record_path(profile, id))
        else {
            continue;
        };
        let Ok(Some(proof)) = aria2_completion::read(&path) else {
            continue;
        };
        if proof["target_path"].as_str().map(Path::new) != Some(target)
            || proof["process_id"] != pid
        {
            continue;
        }
        if proof["download_protection"].is_object() {
            protection.push(json!({"file":item["filename"],"protection":proof["download_protection"]}));
        }
        match proof["state"].as_str() {
            Some("completed") => {
                if serde_json::from_value::<FileSnapshot>(proof["file"].clone())
                    .is_ok_and(|file| file.still_matches(target))
                {
                    completed += 1;
                }
            }
            Some("failed" | "verification_failed" | "protection_failed") => failed += 1,
            Some("running" | "scanning") => downloading += 1,
            _ => {}
        }
    }
    let total = (submissions.len() as u64).saturating_add(not_submitted);
    let state = if total > 0 && completed == total {
        "completed"
    } else if downloading > 0 {
        "downloading"
    } else if failed > 0 {
        "download_failed"
    } else {
        "submitted"
    };
    let mut progress = json!({"state":state,"files_total":total,"files_completed":completed,"files_failed":failed});
    if !protection.is_empty() {
        progress["download_protection"] = json!(protection);
    }
    progress
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(id: &str) -> Map<String, Value> {
        json!({"job_id":id}).as_object().unwrap().clone()
    }

    fn store(directory: &Path, result: Value) -> PathBuf {
        let records = directory.join("torrentx-execution");
        std::fs::create_dir_all(&records).unwrap();
        let path = records.join(format!("{}.json", "a".repeat(32)));
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({"operation":"download_watch","result":result})).unwrap(),
        )
        .unwrap();
        path
    }

    #[tokio::test]
    async fn remote_status_projects_known_selection_and_retains_full_access() {
        let dir = tempfile::tempdir().unwrap();
        let id = "a".repeat(32);
        let entries = (0..1200)
            .map(|n| json!({"id":n,"path":format!("Season/E{n:04}.mkv")}))
            .collect::<Vec<_>>();
        let result = json!({"remote_host":"pc","state":"completed","files":entries,
                            "completion_confirmed":true,"transfer_id":"42"});
        let path = store(dir.path(), result.clone());
        let record = json!({"operation":"download","remote_selected_path":"/Season/E0600.mkv","result":result});
        std::fs::write(&path, record.to_string()).unwrap();
        let args = arguments(&id);
        let compact = read_in(Some(dir.path()), &args).await;
        let mut full_args = args.clone();
        full_args.insert("view".into(), json!("full"));
        let full = read_in(Some(dir.path()), &full_args).await;
        assert_eq!(compact["files"], json!([entries[600]]));
        assert_eq!(compact["manifest_file_count"], 1200);
        assert_eq!(compact["file_scope"], "selected");
        assert_eq!(full["files"], json!(entries));
        for key in ["job_id", "transfer_id", "state", "completion_confirmed"] {
            assert_eq!(compact[key], full[key]);
        }
        assert!(compact["remote_selected_path"].is_null());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), record.to_string());
        println!(
            "remote_status_full_bytes={} compact_bytes={}",
            full.to_string().len(),
            compact.to_string().len()
        );
        let mut waiting = record.clone();
        waiting["result"]["state"] = json!("waiting_provider");
        waiting["result"]["remote_auto_wait"] = json!(true);
        std::fs::write(path, waiting.to_string()).unwrap();
        assert_eq!(
            read_in(Some(dir.path()), &args).await["files"],
            full["files"]
        );
    }

    #[tokio::test]
    async fn submitted_remote_jobs_require_live_status() {
        let dir = tempfile::tempdir().unwrap();
        for state in ["submitted", "submission_unknown", "downloading"] {
            store(dir.path(), json!({"state":state,"remote_host":"media-host"}));
            let result = read_in(Some(dir.path()), &arguments(&"a".repeat(32))).await;
            assert_eq!(result["remote_host"], "media-host");
            assert!(requires_remote_poll(&result));
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn local_aria2_status_requires_verified_file_and_every_submission() {
        use super::super::{aria2_completion, local_job};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.mp4");
        std::fs::write(&file, b"known download").unwrap();
        let opened = aria2_completion::lock_read(&file).unwrap();
        let snapshot = aria2_completion::FileSnapshot::from_file(&opened).unwrap();
        drop(opened);
        let proof_id = "b".repeat(32);
        let proof = aria2_completion::record_path(dir.path(), &proof_id).unwrap();
        std::fs::create_dir_all(proof.parent().unwrap()).unwrap();
        let submission = json!({"state":"submitted","client":"aria2","target_path":file,
            "process_id":37,"completion_proof_id":proof_id});
        let id = "a".repeat(32);
        let args = arguments(&id);
        let job = store(dir.path(), json!({}));
        local_job::write_record(
            &job,
            &json!({"operation":"download","result":{
            "state":"submitted","submissions":[submission]}}),
        )
        .unwrap();

        assert_eq!(
            read_in(Some(dir.path()), &args).await["download_progress"]["state"],
            "submitted"
        );
        local_job::write_record(
            &proof,
            &json!({"state":"running","target_path":file,"process_id":37}),
        )
        .unwrap();
        assert_eq!(
            read_in(Some(dir.path()), &args).await["download_progress"]["state"],
            "downloading"
        );
        local_job::write_record(
            &proof,
            &json!({"state":"completed","target_path":file,
            "process_id":37,"file":snapshot}),
        )
        .unwrap();
        let completed = read_in(Some(dir.path()), &args).await;
        assert_eq!(completed["completion_confirmed"], true);
        assert_eq!(completed["state"], "completed");
        assert_eq!(completed["submission_state"], "submitted");
        assert_eq!(completed["target_path"], json!(file));
        assert_eq!(
            download_progress(dir.path(), &[submission], 1)["state"],
            "submitted"
        );
        std::fs::write(&file, b"replacement").unwrap();
        let replaced = read_in(Some(dir.path()), &args).await;
        assert_eq!(replaced["completion_confirmed"], false);
        assert_eq!(replaced["state"], "submitted");
        assert!(replaced.get("target_path").is_none());
        local_job::write_record(
            &proof,
            &json!({"state":"failed","target_path":file,"process_id":37}),
        )
        .unwrap();
        assert_eq!(
            read_in(Some(dir.path()), &args).await["download_progress"]["state"],
            "download_failed"
        );
    }

    #[tokio::test]
    async fn remote_waiter_keeps_ownership_of_provider_preparation() {
        let dir = tempfile::tempdir().unwrap();
        store(dir.path(), json!({"state":"waiting_provider","service":"torbox",
            "transfer_id":"87","remote_host":"media-host","remote_auto_wait":true}));
        let result = read_in(Some(dir.path()), &arguments(&"a".repeat(32))).await;
        assert_eq!(result["state"], "waiting_provider");
        assert_eq!(result["transfer_id"], "87");
        assert!(!requires_remote_poll(&result));
    }

    #[tokio::test]
    async fn rereads_watcher_progress_and_preserves_full_result_contract() {
        let dir = tempfile::tempdir().unwrap();
        let id = "a".repeat(32);
        store(
            dir.path(),
            json!({"state":"scheduled","completion_confirmed":false}),
        );
        assert_eq!(
            read_in(Some(dir.path()), &arguments(&id)).await["state"],
            "scheduled"
        );
        store(
            dir.path(),
            json!({"state":"completed","completion_confirmed":true,"details":{"bytes":123},"job_id":"stale"}),
        );
        assert_eq!(
            read_in(Some(dir.path()), &arguments(&id)).await,
            json!({"schema_version":1,"operation":"status","state":"completed","completion_confirmed":true,"details":{"bytes":123},"job_id":id})
        );
    }

    #[tokio::test]
    async fn bounded_wait_reads_the_same_completion_as_repeated_status_calls() {
        let dir = tempfile::tempdir().unwrap();
        let id = "a".repeat(32);
        let args = arguments(&id);
        let cancel = CancellationToken::new();
        let completed = json!({"state":"completed","completion_confirmed":true,"details":{"bytes":123}});
        let mut measurements = Vec::new();
        for use_wait in [false, true] {
            let path = store(dir.path(), json!({"state":"running","completion_confirmed":false}));
            let result = completed.clone();
            let start = std::time::Instant::now();
            let worker = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(800)).await;
                super::super::local_job::write_record(
                    &path, &json!({"operation":"download_watch","result":result})
                ).unwrap();
            });
            let mut calls = 1;
            let mut receipt = wait_for_receipt(
                &args, Some(dir.path()), if use_wait { 3_000 } else { 0 }, cancel.clone(),
            ).await;
            while !use_wait && receipt["state"] == "running" && calls < 50 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                receipt = read(&args, Some(dir.path()), cancel.clone()).await;
                calls += 1;
            }
            assert_eq!(receipt["state"], "completed");
            assert_eq!(receipt["details"], completed["details"]);
            assert_eq!(receipt["job_id"], id);
            worker.await.unwrap();
            measurements.push((calls, start.elapsed().as_millis()));
        }
        println!("status_poll_calls={} status_wait_calls={} status_poll_ms={} status_wait_ms={}",
            measurements[0].0, measurements[1].0, measurements[0].1, measurements[1].1);
        assert!(measurements[0].0 > measurements[1].0);

        store(dir.path(), json!({"state":"running"}));
        let result = wait_for_receipt(&args, Some(dir.path()), 1, cancel.clone()).await;
        assert_eq!(result["state"], "running");
        assert_eq!(result["job_id"], id);
        cancel.cancel();
        assert_eq!(wait_for_receipt(&args, Some(dir.path()), 100, cancel).await["state"], "cancelled");

        assert!(!is_locally_monitored_pending(&json!({"state":"submitted","monitoring":"desktop_client"})));
        assert!(!is_locally_monitored_pending(&json!({"state":"waiting_provider"})));
        assert!(!is_locally_monitored_pending(&json!({"state":"needs_selection","remote_auto_wait":true})));
    }

    #[tokio::test]
    async fn waits_across_download_and_subtitle_watcher_phases() {
        let dir = tempfile::tempdir().unwrap();
        let download = "b".repeat(32);
        let file = store(dir.path(), json!({
            "state":"waiting_download","download_job_id":download
        }));
        let worker = tokio::spawn(async move {
            for phase in ["download_completed", "synchronizing", "muxing", "completed"] {
                tokio::time::sleep(Duration::from_millis(120)).await;
                super::super::local_job::write_record(
                    &file, &json!({"operation":"download_watch","result":{
                        "state":phase,"download_job_id":download
                    }}),
                ).unwrap();
            }
        });
        let id = "a".repeat(32);
        let final_receipt = wait_for_receipt(
            &arguments(&id), Some(dir.path()), 2000, CancellationToken::new(),
        ).await;
        assert_eq!(final_receipt["state"], "completed");
        assert_eq!(final_receipt["job_id"], id);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn cloud_preparation_refreshes_natively_without_returning_stale_data() {
        let dir = tempfile::tempdir().unwrap();
        for state in [
            "waiting_provider",
            "needs_selection",
            "provider_ready",
            "cache_miss",
        ] {
            store(
                dir.path(),
                json!({"state":state,"transfer_id":"owned","service":"torbox"}),
            );
            let result = read_in(Some(dir.path()), &arguments(&"a".repeat(32))).await;
            assert_eq!(result["state"], "failed");
            assert_eq!(result["operation"], "status");
            assert_eq!(result["error"]["code"], "ProviderError");
            assert_eq!(
                result["error"]["message"],
                "Provider API key is not configured"
            );
            assert!(result.get("job_id").is_none());
        }
    }

    #[tokio::test]
    async fn malformed_provider_identity_cannot_return_stale_readiness_or_pick_another_provider() {
        let dir = tempfile::tempdir().unwrap();
        let id = "a".repeat(32);
        for (transfer, service) in [
            (json!(true), json!("torbox")),
            (json!("owned"), Value::Null),
        ] {
            store(
                dir.path(),
                json!({"state":"provider_ready","transfer_id":transfer,"service":service}),
            );
            let result = read_in(Some(dir.path()), &arguments(&id)).await;
            assert_eq!(result["state"], "failed");
            assert_eq!(result["error"]["code"], "ValueError");
        }
    }

    #[tokio::test]
    async fn invalid_missing_malformed_and_oversize_records_fail_without_a_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let profile = Some(dir.path());
        for id in ["../private", "AAAA"] {
            let error = read_in(profile, &arguments(id)).await;
            assert_eq!(error["error"]["message"], "Invalid job_id");
        }
        let result = read_in(profile, &arguments(&"b".repeat(32))).await;
        assert_eq!(result["error"]["message"], "Unknown job_id");
        let id = "a".repeat(32);
        let request = arguments(&id);
        let path = store(dir.path(), json!({"state":"failed"}));
        for (data, code) in [
            (b"malformed".as_slice(), "JSONDecodeError"),
            (b"\xff", "UnicodeDecodeError"),
            (b"{}", "KeyError"),
            (b"{\"result\":null}", "AttributeError"),
        ] {
            std::fs::write(&path, data).unwrap();
            assert_eq!(read_in(profile, &request).await["error"]["code"], code);
        }
        std::fs::File::create(path)
            .unwrap()
            .set_len(MAX_RECORD_BYTES + 1)
            .unwrap();
        assert_eq!(
            read_in(profile, &request).await["error"]["code"],
            "record_too_large"
        );
    }

    #[tokio::test]
    async fn reads_utf8_bom_and_rejects_extra_fields_before_shortcut() {
        let dir = tempfile::tempdir().unwrap();
        let path = store(
            dir.path(),
            json!({"state":"failed","error":{"message":"خطأ"}}),
        );
        let data = std::fs::read(&path).unwrap();
        std::fs::write(path, [b"\xef\xbb\xbf".as_slice(), data.as_slice()].concat()).unwrap();
        let mut request = arguments(&"a".repeat(32));
        assert_eq!(
            read_in(Some(dir.path()), &request).await["error"]["message"],
            "خطأ"
        );
        request.insert("unknown".into(), json!(true));
        assert_eq!(
            read_in(Some(dir.path()), &request).await["error"]["message"],
            "Missing or unknown operation fields"
        );
    }
}
