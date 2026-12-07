//! Rust transport and receipts for selected HTTPS downloads on Windows SSH hosts.
use super::{
    direct_download::{self, Reference, Request},
    local_job,
    local_paths::safe_filename,
    provider_files::submission::{self, DownloadFile, PreparedDownload, Selection, Source},
    status, storage, torrentio_registry,
};
use data_encoding::BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    ffi::OsStr,
    net::Ipv6Addr,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const SCRIPT: &str = include_str!("../../skills/torrentx/remote_download.ps1");
const MAX_SUBTITLE: u64 = 1024 * 1024;
const BOOTSTRAP: &str = r#"
$ErrorActionPreference='Stop'
[Console]::OutputEncoding=[Text.Encoding]::UTF8
$count=[int][Console]::ReadLine()
if ($count -lt 1 -or $count -gt 20480) { throw 'Invalid request length' }
$encoded=New-Object Text.StringBuilder
for ($i=0; $i -lt $count; $i++) {
    $line=[Console]::ReadLine()
    if (-not $line) { throw 'Incomplete request' }
    [void]$encoded.Append($line)
}
$bytes=[Convert]::FromBase64String($encoded.ToString())
$message=[Text.Encoding]::UTF8.GetString($bytes) | ConvertFrom-Json
& ([scriptblock]::Create($message.script)) -Action $message.action -JobId $message.job_id -Request $message.request -WorkerSource $message.script
"#;

#[derive(Deserialize, Serialize)]
struct Options {
    host: String,
    directory: String,
    wait_ms: u64,
    digest: Option<String>,
    subtitle: Option<Value>,
}

#[derive(Deserialize, Serialize)]
struct Pending {
    transfer_id: String,
    paths: Option<Vec<Value>>,
    all_media: bool,
    options: Options,
    deadline: u64,
}

fn valid_host(host: &str) -> bool {
    fn plain(text: &str, limit: usize, underscore: bool) -> bool {
        let Some(first) = text.bytes().next() else {
            return false;
        };
        text.len() <= limit
            && (first.is_ascii_alphanumeric() || underscore && first == b'_')
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    }
    let host = match host.rsplit_once('@') {
        Some((user, host)) if plain(user, 64, true) => host,
        Some(_) => return false,
        None => host,
    };
    plain(host, 253, false) || host.parse::<Ipv6Addr>().is_ok()
}

async fn ssh(host: &str, action: &str, id: &str, request: Value, wait: u64) -> Value {
    if !valid_host(host) {
        return json!({"state":"failed","error":{"code":"invalid_remote_host","message":"Invalid SSH destination"}});
    }
    let input = BASE64.encode(
        &serde_json::to_vec(&json!({
            "script":SCRIPT,"action":action,"job_id":id,"request":request
        }))
        .expect("serializable transport input"),
    );
    let mut framed = format!("{}\n", input.len().div_ceil(768)).into_bytes();
    for chunk in input.as_bytes().chunks(768) {
        framed.extend(chunk);
        framed.push(b'\n');
    }
    let bootstrap = BASE64.encode(
        &BOOTSTRAP
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    let deadlines: &[u64] = if action == "preflight" {
        &[10_000, 15_000]
    } else {
        &[25_000 + wait]
    };
    for &deadline in deadlines {
        let result = tokio::time::timeout(Duration::from_millis(deadline), async {
            let mut child = tokio::process::Command::new("ssh")
                .args([
                    "-T",
                    "-o",
                    "BatchMode=yes",
                    "-o",
                    "StrictHostKeyChecking=yes",
                    "-o",
                    "ConnectTimeout=8",
                    "-o",
                    "ServerAliveInterval=5",
                    "-o",
                    "ServerAliveCountMax=2",
                    host,
                    "powershell.exe",
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-EncodedCommand",
                    &bootstrap,
                ])
                .creation_flags(0x08000000)
                .kill_on_drop(true)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let mut stdin = child.stdin.take()?;
            stdin.write_all(&framed).await.ok()?;
            drop(stdin);
            let mut data = Vec::new();
            child
                .stdout
                .take()?
                .take(8 * 1024 * 1024 + 1)
                .read_to_end(&mut data)
                .await
                .ok()?;
            if data.len() > 8 * 1024 * 1024 || !child.wait().await.ok()?.success() {
                return None;
            }
            let value: Value =
                serde_json::from_slice(data.strip_prefix(&[239, 187, 191]).unwrap_or(&data))
                    .ok()?;
            value["state"].is_string().then_some(value)
        })
        .await;
        if let Ok(Some(value)) = result {
            return value;
        }
    }
    match action {
        "status" => json!({"state":"remote_unreachable","completion_confirmed":false}),
        "submit" => json!({"state":"submission_unknown","completion_confirmed":false,
            "reason":"Check execution_status before retrying"}),
        _ => json!({"state":"failed","error":{"code":"remote_unreachable",
            "message":"Could not reach the Windows SSH host with a trusted host key"}}),
    }
}

async fn options(raw: &mut Value) -> Result<Options, &'static str> {
    let fields = raw["download"]
        .as_object_mut()
        .ok_or("Invalid download options")?;
    let host = fields
        .remove("remote_host")
        .and_then(|value| value.as_str().map(str::to_owned))
        .filter(|host| valid_host(host))
        .ok_or("Invalid SSH destination")?;
    let directory = fields
        .get("output_dir")
        .and_then(Value::as_str)
        .filter(|path| {
            let bytes = path.as_bytes();
            bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/')
                && !path.contains(['\r', '\n', '\0'])
        })
        .ok_or("Use an absolute Windows output directory")?
        .to_owned();
    let wait_ms = match fields.remove("remote_wait_ms") {
        Some(value) => value
            .as_u64()
            .filter(|ms| *ms <= 20_000)
            .ok_or("Invalid remote wait")?,
        None => 0,
    };
    let digest = match fields.remove("remote_expected_sha256") {
        Some(value) => Some(
            value
                .as_str()
                .filter(|digest| {
                    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .ok_or("Invalid remote SHA-256")?
                .to_ascii_lowercase(),
        ),
        None => None,
    };
    let subtitle = match fields.remove("remote_subtitle_path") {
        Some(value) => {
            Some(read_subtitle(Path::new(value.as_str().ok_or("Invalid subtitle path")?)).await?)
        }
        None => None,
    };
    Ok(Options {
        host,
        directory,
        wait_ms,
        digest,
        subtitle,
    })
}

async fn read_subtitle(path: &Path) -> Result<Value, &'static str> {
    let extension = path
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if !path.is_absolute()
        || !matches!(extension.as_str(), "srt" | "ass" | "ssa" | "vtt")
        || !tokio::fs::metadata(path)
            .await
            .is_ok_and(|metadata| metadata.is_file())
    {
        return Err("Supply an absolute path to an existing SRT, ASS, SSA or VTT file");
    }
    let input = tokio::fs::File::open(path)
        .await
        .map_err(|_| "Cannot read remote subtitle")?;
    let mut bytes = Vec::new();
    input
        .take(MAX_SUBTITLE + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "Cannot read remote subtitle")?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_SUBTITLE {
        return Err("Remote subtitle must be between 1 byte and 1 MiB");
    }
    Ok(
        json!({"extension":format!(".{extension}"),"size_bytes":bytes.len(),
            "sha256":format!("{:x}",Sha256::digest(&bytes)),"data":BASE64.encode(&bytes)}),
    )
}

fn error(message: &str) -> Value {
    local_job::failure("download", "invalid_request", message)
}

fn merge(target: &mut Value, fields: Value) {
    if let (Some(to), Value::Object(from)) = (target.as_object_mut(), fields) {
        to.extend(from);
    }
}

fn record_path(profile: &Path, id: &str) -> PathBuf {
    profile
        .join("torrentx-execution")
        .join(format!("{id}.json"))
}

fn manifest_path(profile: &Path, id: &str) -> PathBuf {
    profile.join("torrentx-remote").join(format!("{id}.json"))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn selected_path(paths: Option<&[Value]>) -> Option<&str> {
    match paths {
        Some([path]) => path.as_str(),
        _ => None,
    }
}

fn save(profile: &Path, id: &str, result: &Value, selected: Option<&str>) -> std::io::Result<()> {
    let mut record = json!({"operation":"download","result":result});
    if let Some(selected) = selected {
        record["remote_selected_path"] = json!(selected);
    }
    local_job::write_record(&record_path(profile, id), &record)
}

async fn deliver(files: Vec<DownloadFile>, options: &Options, id: &str, wait: u64) -> Value {
    if files.is_empty()
        || files.len() != 1 && (options.digest.is_some() || options.subtitle.is_some())
    {
        return error("The remote subtitle or SHA-256 requires exactly one selected media file");
    }
    let mut targets = HashSet::new();
    let mut batch = Vec::with_capacity(files.len());
    for file in files {
        if direct_download::validate_https(&file.url).is_err() || file.name.trim().is_empty() {
            return error("Remote delivery requires valid HTTPS links and named files");
        }
        let name = safe_filename(&file.name);
        if !targets.insert(name.to_lowercase()) {
            return error("Remote file targets must be unique");
        }
        batch.push(json!({"name":name,"url":file.url,"size_bytes":file.size_bytes}));
    }
    let mut request = json!({"directory":options.directory,"files":batch,"wait_ms":wait});
    if let Some(ref subtitle) = options.subtitle {
        request["subtitle"] = subtitle.clone();
    }
    if let Some(ref digest) = options.digest {
        request["expected_sha256"] = json!(digest);
    }
    ssh(&options.host, "submit", id, request, wait).await
}

fn project(receipt: &mut Value, view: &Value, selected: Option<&str>) {
    if view != "full"
        && matches!(
            receipt["state"].as_str(),
            Some("submitted" | "downloading" | "completed")
        )
        && let Some(path) = selected
    {
        direct_download::project_selected_provider_file(path, receipt);
    }
}

pub(super) async fn submit(
    mut args: Value,
    profile: Option<&Path>,
    cancel: CancellationToken,
) -> Value {
    let opts = match options(&mut args).await {
        Ok(value) => value,
        Err(message) => return error(message),
    };
    let request = match Request::parse(&args) {
        Ok(value) => value,
        Err(message) => return error(message),
    };
    if request.client != "auto" {
        return error("Remote downloads automatically select aria2, curl or PowerShell");
    }
    if matches!(request.reference, Reference::Magnet(_)) && request.service == "none" {
        return error("Remote magnet delivery requires a debrid provider");
    }
    let selected = selected_path(request.paths);
    let cloud = matches!(
        request.reference,
        Reference::Magnet(_) | Reference::Cloud { .. }
    );
    if cloud && selected.is_none() && (opts.digest.is_some() || opts.subtitle.is_some()) {
        return error(
            "Select exactly one provider file when supplying a remote subtitle or SHA-256",
        );
    }
    let Some(profile) = profile
        .map(Path::to_path_buf)
        .or_else(status::config_directory)
    else {
        return error("Could not resolve the execution directory");
    };
    let id = local_job::next_job_id();
    if cancel.is_cancelled() {
        return json!({"state":"cancelled"});
    }
    if save(&profile, &id, &json!({"state":"executing"}), selected).is_err() {
        return error("Could not create the remote execution record");
    }
    let mut prepared = match request.reference {
        Reference::Https(url) => direct(url, request.filename),
        Reference::Torrentio(token) => {
            let result = torrentio_registry::resolve(
                token,
                request.allow_provider_download,
                cancel.clone(),
                50,
                Some(&profile),
            )
            .await;
            if result["state"] == "ready" {
                direct(
                    result["url"].as_str().unwrap_or(""),
                    request.filename.or(result["filename"].as_str()),
                )
            } else {
                let mut result = result;
                if let Some(fields) = result.as_object_mut() {
                    fields.remove("url");
                }
                PreparedDownload {
                    receipt: result,
                    files: Vec::new(),
                }
            }
        }
        reference => {
            let (provider, source) = match reference {
                Reference::Cloud { service, id } => (service, Source::Existing(id)),
                Reference::Magnet(uri) => (
                    if request.service == "auto" {
                        "torbox"
                    } else {
                        request.service
                    },
                    Source::Magnet(uri),
                ),
                _ => unreachable!(),
            };
            let check = ssh(
                &opts.host,
                "preflight",
                &id,
                json!({"directory":opts.directory}),
                0,
            )
            .await;
            if check["state"] == "remote_ready" && !cancel.is_cancelled() {
                submission::prepare(
                    provider,
                    source,
                    Selection {
                        paths: request.paths,
                        all_media: request.all_media,
                    },
                    Some(&profile),
                    &cancel,
                )
                .await
            } else {
                PreparedDownload {
                    receipt: if cancel.is_cancelled() {
                        json!({"state":"cancelled"})
                    } else {
                        check
                    },
                    files: Vec::new(),
                }
            }
        }
    };
    prepared.receipt["job_id"] = json!(id);
    prepared.receipt["remote_host"] = json!(opts.host);
    if !prepared.files.is_empty() && !cancel.is_cancelled() {
        merge(
            &mut prepared.receipt,
            deliver(prepared.files, &opts, &id, opts.wait_ms).await,
        );
    } else if prepared.receipt["state"] == "waiting_provider"
        && prepared.receipt["service"] == "torbox"
        && let Some(transfer) = prepared.receipt["transfer_id"].as_str()
        && !cancel.is_cancelled()
    {
        let pending = Pending {
            transfer_id: transfer.to_owned(),
            paths: request.paths.map(<[_]>::to_vec),
            all_media: request.all_media,
            deadline: now() + 86400,
            options: opts,
        };
        prepared.receipt["remote_auto_wait"] = json!(true);
        prepared.receipt["deadline_at"] = json!(pending.deadline);
        let launched = schedule(&profile, &id, &pending, &prepared.receipt, selected);
        if launched.is_ok() {
            let arguments = Map::from_iter([("job_id".into(), json!(id))]);
            let mut receipt = status::wait_for_receipt(
                &arguments,
                Some(&profile),
                pending.options.wait_ms,
                cancel,
            )
            .await;
            receipt["operation"] = json!("download");
            return receipt;
        }
        prepared.receipt["remote_auto_wait"] = json!(false);
        prepared.receipt["worker_error"] = json!("Remote transfer coordinator did not start");
    }
    finish(&profile, &id, prepared.receipt, selected, &Value::Null)
}

fn direct(url: &str, filename: Option<&str>) -> PreparedDownload {
    let fallback = url::Url::parse(url).ok().and_then(|parsed| {
        let encoded = parsed.path_segments()?.next_back()?;
        percent_encoding::percent_decode_str(encoded)
            .decode_utf8()
            .ok()
            .map(|name| name.into_owned())
    });
    PreparedDownload {
        receipt: json!({}),
        files: vec![DownloadFile {
            name: filename.map(str::to_owned).or(fallback).unwrap_or_default(),
            url: url.to_owned(),
            size_bytes: None,
        }],
    }
}

fn finish(
    profile: &Path,
    id: &str,
    mut receipt: Value,
    selected: Option<&str>,
    view: &Value,
) -> Value {
    receipt["schema_version"] = json!(1);
    receipt["operation"] = json!("download");
    receipt["job_id"] = json!(id);
    if save(profile, id, &receipt, selected).is_err() {
        receipt["status_persistence_failed"] = json!(true);
    }
    project(&mut receipt, view, selected);
    receipt
}

fn schedule(
    profile: &Path,
    id: &str,
    pending: &Pending,
    receipt: &Value,
    selected: Option<&str>,
) -> std::io::Result<()> {
    let manifest = manifest_path(profile, id);
    local_job::write_record(&manifest, &json!(pending))?;
    save(profile, id, receipt, selected)?;
    let launched = Command::new(std::env::current_exe()?)
        .args(["remote-download-worker", id])
        .env("TORRENTX_CONFIG_DIR", profile)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x00000008 | 0x00000200)
        .spawn();
    if launched.is_err() {
        let _ = std::fs::remove_file(manifest);
    }
    launched.map(|_| ())
}

pub async fn run(id: &str) -> Result<(), String> {
    if !valid_id(id) {
        return Err("Invalid remote job ID".into());
    }
    let profile = status::config_directory().ok_or("Could not resolve execution directory")?;
    let path = manifest_path(&profile, id);
    let cancel = CancellationToken::new();
    let _claim = storage::acquire(&path.with_extension("lock"), &cancel)?
        .ok_or("Coordinator already running")?;
    let Some(fields) = local_job::read_record(&path)? else {
        return Ok(());
    };
    let pending: Pending =
        serde_json::from_value(Value::Object(fields)).map_err(|_| "Invalid pending remote job")?;
    let mut result = json!({"service":"torbox","transfer_id":pending.transfer_id,
        "remote_host":pending.options.host,"completion_confirmed":false});
    let selection = Selection {
        paths: pending.paths.as_deref(),
        all_media: pending.all_media,
    };
    let mut delay = if pending.options.wait_ms >= 5000 {
        3
    } else {
        20
    };
    loop {
        tokio::time::sleep(Duration::from_secs(delay)).await;
        if now() >= pending.deadline {
            result["state"] = json!("provider_wait_timeout");
            break;
        }
        let prepared = submission::prepare(
            "torbox",
            Source::Existing(&pending.transfer_id),
            selection,
            Some(&profile),
            &cancel,
        )
        .await;
        if prepared.receipt["state"] == "waiting_provider" {
            delay = if delay == 3 && pending.options.wait_ms >= 11000 {
                6
            } else {
                20
            };
            continue;
        }
        merge(&mut result, prepared.receipt);
        if !prepared.files.is_empty() {
            merge(
                &mut result,
                deliver(prepared.files, &pending.options, id, 0).await,
            );
        }
        break;
    }
    let receipt = finish(
        &profile,
        id,
        result,
        selected_path(pending.paths.as_deref()),
        &Value::Null,
    );
    if receipt["status_persistence_failed"] == true {
        return Err("Could not save remote worker result".into());
    }
    std::fs::remove_file(path).map_err(|error| error.to_string())
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) async fn poll(profile: Option<&Path>, id: &str, view: &Value, wait: u64) -> Value {
    let directory = profile
        .map(Path::to_path_buf)
        .or_else(status::config_directory);
    let Some(directory) = directory.filter(|_| valid_id(id)) else {
        return error("Invalid remote job ID");
    };
    let Ok(Some(record)) = local_job::read_record(&record_path(&directory, id)) else {
        return error("Unknown remote job ID");
    };
    let Some(mut result) = record
        .get("result")
        .filter(|value| value.is_object())
        .cloned()
    else {
        return error("Invalid remote execution record");
    };
    let selected = record.get("remote_selected_path").and_then(Value::as_str);
    if status::requires_remote_poll(&result)
        && let Some(host) = result["remote_host"].as_str()
    {
        let live = ssh(host, "status", id, json!({"wait_ms":wait}), wait).await;
        let completed = live["state"] == "completed" && live["completion_confirmed"] == true;
        merge(&mut result, live);
        if completed {
            let _ = save(&directory, id, &result, selected);
        }
    }
    result["schema_version"] = json!(1);
    result["job_id"] = json!(id);
    result["operation"] = json!("status");
    project(&mut result, view, selected);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn completed_direct_receipt_needs_no_selection_or_ssh_connection() {
        let profile = tempfile::tempdir().unwrap();
        let id = "a".repeat(32);
        save(
            profile.path(),
            &id,
            &json!({"state":"completed","remote_host":"offline-test-host","completion_confirmed":true}),
            None,
        )
        .unwrap();
        let result = poll(Some(profile.path()), &id, &Value::Null, 0).await;
        assert_eq!(result["state"], "completed");
        assert_eq!(result["completion_confirmed"], true);
        assert_eq!(result["job_id"], id);
    }

    #[tokio::test]
    async fn pending_provider_job_returns_the_same_completed_receipt() {
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().to_owned();
        let id = "b".repeat(32);
        let selected = "Season/E01.mkv";
        save(
            &path,
            &id,
            &json!({"state":"waiting_provider","service":"torbox",
            "transfer_id":"42","remote_host":"fixture-host","remote_auto_wait":true}),
            Some(selected),
        )
        .unwrap();
        let writer_id = id.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            finish(
                &path,
                &writer_id,
                json!({"state":"completed","service":"torbox",
                "transfer_id":"42","remote_host":"fixture-host","completion_confirmed":true}),
                Some(selected),
                &Value::Null,
            )
        });
        let fields = Map::from_iter([("job_id".into(), json!(id))]);
        let completed = status::wait_for_receipt(
            &fields,
            Some(profile.path()),
            3000,
            CancellationToken::new(),
        )
        .await;
        writer.await.unwrap();
        assert_eq!(completed["state"], "completed", "{completed}");
        assert_eq!(completed["job_id"], id);
        assert_eq!(completed["transfer_id"], "42");
        assert_eq!(completed["completion_confirmed"], true);
    }

    #[test]
    fn validates_ssh_aliases_without_accepting_options_or_shell_text() {
        for host in ["pc", "user@workstation.example", "::1", "user@2001:db8::42"] {
            assert!(valid_host(host), "{host}");
        }
        for host in [
            "",
            "-oProxyCommand=x",
            "pc;exit",
            "bad user@pc",
            "user@@pc",
            "pc\nextra",
        ] {
            assert!(!valid_host(host), "{host:?}");
        }
    }
}
