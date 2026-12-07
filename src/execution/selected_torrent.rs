//! Download an explicitly selected torrent file through a durable native worker.
use super::{download_protection, local_job, status, storage};
use crate::{
    TorrentReference,
    media::{MediaInput, MediaInspectionRequest},
    torrent::{
        RqbitService, TorrentFailure, TorrentRuntime, TorrentService, TorrentServiceLimits, catalog,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

const OPERATION: &str = "download";
const TRANSFER_DEADLINE: Duration = Duration::from_secs(2 * 60 * 60);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    reference: Reference,
    download: Options,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    kind: String,
    torrent: TorrentReference,
    info_hash_v1: String,
    file_id: usize,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Options {
    output_dir: PathBuf,
}

#[derive(Deserialize, Serialize)]
struct Plan {
    request: Request,
    rqbit: PathBuf,
    cache_directory: PathBuf,
}

pub(crate) async fn submit(
    args: Value,
    runtime: &TorrentRuntime,
    cancel: CancellationToken,
) -> Value {
    let request: Request = match serde_json::from_value(args) {
        Ok(request) => request,
        Err(_) => {
            return local_job::failure(
                OPERATION,
                "invalid_request",
                "Supply a torrent_file reference and download.output_dir",
            );
        }
    };
    if request.reference.kind != "torrent_file"
        || request.reference.info_hash_v1.len() != 40
        || !request
            .reference
            .info_hash_v1
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        || request.reference.file_id >= 10000
        || !request.download.output_dir.is_absolute()
        || !request.download.output_dir.is_dir()
        || crate::torrent::validate_reference(&request.reference.torrent).is_err()
    {
        return local_job::failure(
            OPERATION,
            "invalid_request",
            "Use the original torrent reference, info_hash_v1 and file ID from the catalog, and an existing absolute output directory",
        );
    }
    let plan = Plan {
        request,
        rqbit: runtime.rqbit.clone(),
        cache_directory: runtime.cache_directory.clone(),
    };
    tokio::task::spawn_blocking(move || schedule(plan, &cancel))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| {
            local_job::failure(
                OPERATION,
                "torrent_worker_failed",
                "Could not schedule the selected torrent file",
            )
        })
}

fn record(directory: &Path, id: &str, result: &Value) -> std::io::Result<()> {
    local_job::write_record(
        &directory
            .join("torrentx-execution")
            .join(format!("{id}.json")),
        &json!({"operation":OPERATION,"result":result}),
    )
}

fn manifest(directory: &Path, id: &str) -> PathBuf {
    directory
        .join("torrentx-torrent-download")
        .join(format!("{id}.json"))
}

fn schedule(plan: Plan, cancel: &CancellationToken) -> Result<Value, String> {
    if cancel.is_cancelled() {
        return Ok(json!({"state":"cancelled"}));
    }
    let directory = status::config_directory().ok_or("Missing execution directory")?;
    let id = local_job::next_job_id();
    let path = manifest(&directory, &id);
    let payload = serde_json::to_value(&plan).map_err(|error| error.to_string())?;
    local_job::write_record(&path, &payload).map_err(|error| error.to_string())?;
    let mut receipt = json!({"schema_version":1,"operation":OPERATION,"job_id":id,
        "state":"scheduled","monitoring":"torrent_worker","completion_confirmed":false,
        "info_hash_v1":plan.request.reference.info_hash_v1,"file_id":plan.request.reference.file_id});
    record(&directory, &id, &receipt).map_err(|error| error.to_string())?;
    let launched = std::env::current_exe().and_then(|exe| {
        Command::new(exe)
            .args(["torrent-download-worker", &id])
            .env("TORRENTX_CONFIG_DIR", &directory)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x00000008 | 0x00000200)
            .spawn()
    });
    if launched.is_err() {
        receipt["state"] = json!("failed");
        receipt["error"] =
            json!({"code":"torrent_worker_failed","message":"Could not start the torrent worker"});
        record(&directory, &id, &receipt).map_err(|error| error.to_string())?;
        let _ = std::fs::remove_file(path);
    }
    Ok(receipt)
}

pub async fn run(id: &str) -> Result<(), String> {
    if id.len() != 32
        || !id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("Invalid torrent download job ID".into());
    }
    let directory = status::config_directory().ok_or("Missing execution directory")?;
    let path = manifest(&directory, id);
    let cancel = CancellationToken::new();
    let _lock = storage::acquire(&path.with_extension("lock"), &cancel)?
        .ok_or("Torrent download worker already active")?;
    let Some(fields) = local_job::read_record(&path)? else {
        return Ok(());
    };
    let plan: Plan = serde_json::from_value(Value::Object(fields))
        .map_err(|_| "Invalid selected torrent job")?;
    let base = json!({"state":"running","monitoring":"torrent_worker","completion_confirmed":false,
        "info_hash_v1":plan.request.reference.info_hash_v1,"file_id":plan.request.reference.file_id});
    record(&directory, id, &base).map_err(|error| error.to_string())?;
    let limits = TorrentServiceLimits {
        timeout_seconds: 120,
    };
    let runtime = TorrentRuntime {
        rqbit: plan.rqbit,
        cache_directory: plan.cache_directory,
        download_limit_bytes_per_second: None,
    };
    let result = match RqbitService::start(&runtime, &limits, &cancel).await {
        Ok(service) => {
            let result = tokio::time::timeout(
                TRANSFER_DEADLINE,
                transfer(
                    &plan.request,
                    &service,
                    &runtime.cache_directory,
                    &directory,
                    id,
                    base.clone(),
                ),
            )
            .await
            .unwrap_or_else(|_| {
                Err(TorrentFailure::new(
                    "torrent_download_timeout",
                    "Timed out waiting for the selected torrent file",
                ))
            });
            match service.shutdown().await {
                Ok(()) => result,
                Err(error) => match result {
                    Ok(mut receipt) => {
                        receipt["cleanup_error"] =
                            json!({"code":error.code,"message":error.message});
                        Ok(receipt)
                    }
                    Err(error) => Err(error),
                },
            }
        }
        Err(error) => Err(error),
    };
    let receipt = result.unwrap_or_else(|error| {
        let mut failure = base;
        failure["state"] = json!("failed");
        failure["error"] = json!({"code":error.code,"message":error.message});
        failure
    });
    record(&directory, id, &receipt).map_err(|error| error.to_string())?;
    std::fs::remove_file(path).map_err(|error| error.to_string())
}

async fn transfer(
    request: &Request,
    service: &dyn TorrentService,
    cache_directory: &Path,
    directory: &Path,
    id: &str,
    mut receipt: Value,
) -> Result<Value, TorrentFailure> {
    let reference = &request.reference;
    let metadata = service.metadata(&reference.torrent).await?;
    let torrent = catalog(
        reference.torrent.clone(),
        reference.torrent.clone(),
        metadata,
    )?;
    if torrent.info_hash_v1 != reference.info_hash_v1 {
        return Err(TorrentFailure::new(
            "torrent_identity_mismatch",
            "The chosen torrent identity changed",
        ));
    }
    let file = torrent.selected_file(reference.file_id)?;
    let name = file.path.rsplit('/').next().unwrap_or(&file.path);
    crate::season_audit::path_within_root(&request.download.output_dir).map_err(|_| {
        TorrentFailure::new(
            "unsafe_download_directory",
            "Choose a local folder without links or junctions",
        )
    })?;
    let output_dir = request.download.output_dir.canonicalize()?;
    let target = output_dir.join(name);
    let lock = output_dir.join(format!(
        ".torrentx-{:x}.lock",
        Sha256::digest(name.to_lowercase().as_bytes())
    ));
    let _guard = storage::acquire(&lock, &CancellationToken::new())
        .map_err(|message| TorrentFailure::new("torrent_destination_busy", message))?
        .ok_or_else(|| {
            TorrentFailure::new(
                "torrent_destination_busy",
                "Another job owns the destination",
            )
        })?;
    match std::fs::symlink_metadata(&target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => {
            return Err(TorrentFailure::new(
                "destination_exists",
                "The destination file already exists",
            ));
        }
    }
    let size = file.size_bytes;
    let output_space = storage::volume_and_free(&output_dir).map_err(|_| {
        TorrentFailure::new("storage_unavailable", "Could not check the destination volume")
    })?;
    let cache_space = storage::volume_and_free(&cache_directory.canonicalize()?).map_err(|_| {
        TorrentFailure::new("storage_unavailable", "Could not check the torrent cache volume")
    })?;
    receipt["storage"] = download_storage(size, &output_space, &cache_space);
    if receipt["storage"]["fits"] != true {
        receipt["state"] = json!("failed");
        receipt["error"] = json!({"code":"insufficient_space",
            "message":"There is not enough space for the selected file and the torrent cache"});
        return Ok(receipt);
    }
    let input = service.open_file_on_demand(&torrent, file).await?;
    MediaInspectionRequest {
        input: input.clone(),
        limits: Default::default(),
        selection: Default::default(),
    }
    .validate()?;
    let MediaInput::DownloadService { url, size_bytes } = input else {
        return Err(TorrentFailure::new(
            "invalid_torrent_source",
            "Expected a private torrent reader",
        ));
    };
    if size_bytes != size {
        return Err(TorrentFailure::new(
            "torrent_size_changed",
            "Torrent reader size differs from the catalog",
        ));
    }
    let range = format!("bytes 0-{}/{size}", size - 1);
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .read_timeout(Duration::from_secs(120))
        .build()
        .map_err(read_error)?;
    let mut response = client
        .get(url)
        .header("Range", format!("bytes=0-{}", size - 1))
        .header("Accept-Encoding", "identity")
        .send()
        .await
        .map_err(read_error)?;
    if response.status() != 206
        || response
            .headers()
            .get("content-range")
            .and_then(|value| value.to_str().ok())
            != Some(range.as_str())
        || response
            .headers()
            .get("content-encoding")
            .is_some_and(|value| value != "identity")
    {
        return Err(TorrentFailure::new(
            "invalid_torrent_range",
            "Torrent reader did not return the selected file",
        ));
    }
    let temp = tempfile::NamedTempFile::new_in(&output_dir)?;
    let mut destination = tokio::fs::File::from_std(temp.reopen()?);
    let mut bytes = 0;
    let mut digest = Sha256::new();
    receipt["state"] = json!("downloading");
    receipt["file"] = json!(file);
    receipt["total_bytes"] = json!(size);
    receipt["bytes_downloaded"] = json!(bytes);
    record(directory, id, &receipt)?;
    let mut last_update = Instant::now();
    while let Some(chunk) = response.chunk().await.map_err(read_error)? {
        bytes += chunk.len() as u64;
        if bytes > size {
            return Err(TorrentFailure::new(
                "torrent_size_changed",
                "Torrent data exceeds the catalog size",
            ));
        }
        destination.write_all(&chunk).await?;
        digest.update(&chunk);
        if last_update.elapsed() >= Duration::from_secs(1) {
            receipt["bytes_downloaded"] = json!(bytes);
            record(directory, id, &receipt)?;
            last_update = Instant::now();
        }
    }
    if bytes != size {
        return Err(TorrentFailure::new(
            "torrent_size_changed",
            "Torrent file ended before the catalog size",
        ));
    }
    destination.sync_all().await?;
    drop(destination);
    let staged = temp.into_temp_path();
    receipt["state"] = json!("scanning_download");
    receipt["bytes_downloaded"] = json!(bytes);
    record(directory, id, &receipt)?;
    let received_digest = digest.finalize();
    let protection =
        match download_protection::scan_and_publish(&staged, &target, size, received_digest.into())
            .await
        {
            Ok(result) => result,
            Err(_) => {
                json!({"engine":"microsoft_defender","verdict":"inconclusive","policy":"held",
            "error":"Could not confirm and publish the exact staged file"})
            }
        };
    let published = protection["published_identity_verified"] == true;
    receipt["download_protection"] = protection;
    if !published {
        receipt["state"] = json!("failed");
        receipt["error"] = json!({
            "code":if receipt["download_protection"]["policy"] == "blocked" {"download_blocked"} else {"download_held"},
            "message":"The download did not pass the publication policy. Review the scan verdict before retrying."
        });
        return Ok(receipt);
    }
    receipt["state"] = json!("completed");
    receipt["completion_confirmed"] = json!(true);
    receipt["bytes_downloaded"] = json!(bytes);
    receipt["sha256"] = json!(format!("{received_digest:x}"));
    receipt["target_path"] = json!(storage::display_path(&target));
    receipt["evidence_source"] = json!("verified_torrent_pieces_and_exact_file_size");
    Ok(receipt)
}

fn download_storage(size: u64, output: &(String, u64), cache: &(String, u64)) -> Value {
    let volumes = if output.0 == cache.0 {
        vec![json!({"volume":output.0,"available_bytes":output.1.min(cache.1),
            "required_bytes":size.saturating_mul(2)})]
    } else {
        vec![
            json!({"volume":output.0,"available_bytes":output.1,"required_bytes":size}),
            json!({"volume":cache.0,"available_bytes":cache.1,"required_bytes":size}),
        ]
    };
    let fits = if output.0 == cache.0 {
        size <= output.1.min(cache.1) / 2
    } else {
        size <= output.1 && size <= cache.1
    };
    json!({"fits":fits,"volumes":volumes,"reserved":false})
}

#[cfg(test)]
#[test]
fn download_preflight_checks_both_copies_per_volume() {
    let output = ("d:".into(), 100);
    let cache = ("d:".into(), 102);
    assert_eq!(download_storage(50, &output, &cache)["fits"], true);
    assert_eq!(download_storage(51, &output, &cache)["fits"], false);
    let cache = ("e:".into(), 49);
    assert_eq!(download_storage(50, &output, &cache)["fits"], false);
    assert_eq!(download_storage(49, &output, &cache)["fits"], true);
}

fn read_error(_: reqwest::Error) -> TorrentFailure {
    TorrentFailure::new(
        "torrent_download_read_failed",
        "Could not read the exact file from the torrent service",
    )
}
