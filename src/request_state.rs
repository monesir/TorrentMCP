//! Durable, agent-authored progress. Saving progress never executes an action.
use crate::{SearchRequest, analysis::AnalysisRequest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use tokio_util::sync::CancellationToken;

const MAX_RECORD_BYTES: u64 = 1024 * 1024;
const MAX_ARTIFACT_BYTES: u64 = 16 * 1024 * 1024;
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RequestSpec {
    search: SearchRequest,
    analysis: AnalysisRequest,
    /// Agent-authored progress, never proof of execution or synchronization.
    agent_stage: Stage,
    #[serde(default)]
    selected: Option<Selection>,
    #[serde(default)]
    execution_job_ids: Vec<String>,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Planning,
    Searching,
    Selected,
    Inspecting,
    Subtitles,
    Executing,
    Completed,
    Blocked,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Selection {
    Torrent {
        info_hash_v1: String,
        #[serde(default)]
        file_id: Option<u64>,
    },
    Provider {
        service: String,
        transfer_id: String,
        file_id: String,
    },
    Local {
        path: PathBuf,
    },
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ArtifactInput {
    role: String,
    path: PathBuf,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    role: String,
    path: PathBuf,
    bytes: u64,
    sha256: String,
    selection_sha256: String,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema_version: u32,
    request_id: String,
    revision: u64,
    archived: bool,
    request: RequestSpec,
    artifacts: Vec<Artifact>,
}
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Create {
        request: RequestSpec,
        #[serde(default)]
        attach_artifacts: Vec<ArtifactInput>,
    },
    Read {
        request_id: String,
    },
    Update {
        request_id: String,
        expected_revision: u64,
        request: RequestSpec,
        #[serde(default)]
        attach_artifacts: Vec<ArtifactInput>,
    },
    Archive {
        request_id: String,
        expected_revision: u64,
    },
    List {
        #[serde(default)]
        include_archived: bool,
        #[serde(default)]
        after_id: Option<String>,
        #[serde(default = "default_limit")]
        limit: usize,
    },
}
fn default_limit() -> usize {
    20
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn selection_digest(selection: &Option<Selection>) -> String {
    digest(&serde_json::to_vec(selection).unwrap())
}
fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
fn safe_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}
fn validate_path(path: &Path) -> Result<(), String> {
    let text = path.to_string_lossy();
    if !path.is_absolute() || text.len() > 4096 || text.contains("://") || text.starts_with("\\\\")
    {
        return Err("Paths must be absolute local paths, not URLs or network shares".into());
    }
    Ok(())
}
impl RequestSpec {
    fn validate(&self) -> Result<(), String> {
        self.search.validate().map_err(|e| e.to_string())?;
        self.analysis.validate().map_err(|e| e.to_string())?;
        if self.execution_job_ids.len() > 32
            || self.execution_job_ids.iter().any(|id| !safe_identifier(id))
        {
            return Err("At most 32 local execution job IDs; never provider credentials".into());
        }
        match &self.selected {
            Some(Selection::Torrent { info_hash_v1, .. })
                if info_hash_v1.len() != 40
                    || !info_hash_v1.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                return Err("info_hash_v1 must be 40 hex characters".into());
            }
            Some(Selection::Provider {
                service,
                transfer_id,
                file_id,
            }) => {
                if ![
                    "realdebrid",
                    "alldebrid",
                    "torbox",
                    "premiumize",
                    "debridlink",
                    "offcloud",
                    "easydebrid",
                ]
                .contains(&service.as_str())
                    || !safe_identifier(transfer_id)
                    || !safe_identifier(file_id)
                {
                    return Err("Use supported provider IDs, never keys or signed URLs".into());
                }
            }
            Some(Selection::Local { path }) => validate_path(path)?,
            _ => {}
        }
        Ok(())
    }
}

pub(crate) async fn call(args: Value, cancel: CancellationToken) -> Value {
    let root = std::env::var_os("TORRENTX_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(|p| PathBuf::from(p).join(".gemini/config"))
        });
    let Some(root) = root else {
        return crate::progressive_search::failure("Local config directory unavailable");
    };
    match tokio::task::spawn_blocking(move || {
        Store(root.join("torrentx-requests")).apply(args, &cancel)
    })
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => crate::progressive_search::failure(e),
        Err(_) => crate::progressive_search::failure("Request-state worker failed"),
    }
}

struct Store(PathBuf);
impl Store {
    fn apply(&self, args: Value, cancel: &CancellationToken) -> Result<Value, String> {
        let action: Action = serde_json::from_value(args).map_err(|e| e.to_string())?;
        fs::create_dir_all(&self.0).map_err(|e| e.to_string())?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.0.join("store.lock"))
            .map_err(|e| e.to_string())?;
        lock.try_lock().map_err(|_| {
            "Request state is busy; retry the same request after re-reading its revision"
                .to_string()
        })?;
        if cancel.is_cancelled() {
            return Err("Request-state operation cancelled before writing".into());
        }
        match action {
            Action::Create {
                request,
                attach_artifacts,
            } => {
                request.validate()?;
                if self.ids()?.len() >= 512 {
                    return Err("Request capacity reached (512 records)".into());
                }
                let id = digest(
                    format!(
                        "{}-{}-{}",
                        std::process::id(),
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_nanos(),
                        NEXT_ID.fetch_add(1, Ordering::Relaxed)
                    )
                    .as_bytes(),
                )[..32]
                    .to_owned();
                let mut artifacts = Vec::new();
                refresh_artifacts(&mut artifacts, attach(attach_artifacts, &request.selected, cancel)?);
                let record = Record {
                    schema_version: 1,
                    request_id: id,
                    revision: 1,
                    archived: false,
                    request,
                    artifacts,
                };
                self.write(&record, cancel)?;
                self.view(record, cancel)
            }
            Action::Read { request_id } => self.view(self.load(&request_id)?, cancel),
            Action::Update {
                request_id,
                expected_revision,
                request,
                attach_artifacts,
            } => {
                request.validate()?;
                let mut record = self.load(&request_id)?;
                check_revision(&record, expected_revision)?;
                if record.archived {
                    return Err("Archived request is read-only; create a new request".into());
                }
                let added = attach(attach_artifacts, &request.selected, cancel)?;
                refresh_artifacts(&mut record.artifacts, added);
                if record.artifacts.len() > 32 {
                    return Err("At most 32 artifacts per request".into());
                }
                record.request = request;
                record.revision += 1;
                self.write(&record, cancel)?;
                self.view(record, cancel)
            }
            Action::Archive {
                request_id,
                expected_revision,
            } => {
                let mut record = self.load(&request_id)?;
                check_revision(&record, expected_revision)?;
                if record.archived {
                    return self.view(record, cancel);
                }
                record.archived = true;
                record.revision += 1;
                self.write(&record, cancel)?;
                self.view(record, cancel)
            }
            Action::List {
                include_archived,
                after_id,
                limit,
            } => {
                if !(1..=100).contains(&limit) || after_id.as_ref().is_some_and(|id| !valid_id(id))
                {
                    return Err("Invalid list cursor or limit (1..100)".into());
                }
                let mut rows = Vec::new();
                let mut unreadable = 0;
                for id in self.ids()? {
                    if cancel.is_cancelled() {
                        return Err("Request listing cancelled".into());
                    }
                    if after_id.as_ref().is_some_and(|after| &id <= after) {
                        continue;
                    }
                    let Ok(record) = self.load(&id) else {
                        unreadable += 1;
                        continue;
                    };
                    if record.archived && !include_archived {
                        continue;
                    }
                    rows.push(json!({"request_id":id,"revision":record.revision,"archived":record.archived,"target":record.request.analysis.target,"agent_stage":record.request.agent_stage}));
                    if rows.len() > limit {
                        break;
                    }
                }
                let more = rows.len() > limit;
                rows.truncate(limit);
                let next = if more {
                    rows.last().map(|r| r["request_id"].clone())
                } else {
                    None
                };
                Ok(
                    json!({"schema_version":1,"state":"listed","requests":rows,"next_after_id":next,
                           "unreadable_records_encountered":unreadable}),
                )
            }
        }
    }
    fn ids(&self) -> Result<Vec<String>, String> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.0).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let id = entry.file_name().to_string_lossy().into_owned();
            if valid_id(&id) && entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                ids.push(id);
            }
        }
        ids.sort();
        Ok(ids)
    }
    fn load(&self, id: &str) -> Result<Record, String> {
        if !valid_id(id) {
            return Err("Invalid request_id".into());
        }
        let directory = self.0.join(id);
        let mut revisions = Vec::new();
        for entry in fs::read_dir(&directory).map_err(|_| "Unknown request_id")? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.extension().is_some_and(|e| e == "json")
                && path
                    .file_stem()
                    .and_then(|v| v.to_str())
                    .is_some_and(|s| s.len() == 20 && s.bytes().all(|b| b.is_ascii_digit()))
            {
                revisions.push(path);
            }
        }
        revisions.sort();
        let path = revisions
            .last()
            .ok_or("Request has no committed revision; record was not reset")?;
        let bytes = read_bounded(path, MAX_RECORD_BYTES)?;
        let record: Record = serde_json::from_slice(&bytes)
            .map_err(|_| "Corrupt latest revision; record was not reset")?;
        if record.schema_version != 1
            || record.request_id != id
            || format!("{:020}", record.revision) != path.file_stem().unwrap().to_string_lossy()
        {
            return Err("Request revision identity mismatch".into());
        }
        Ok(record)
    }
    fn write(&self, record: &Record, cancel: &CancellationToken) -> Result<(), String> {
        if record.revision > 1000 {
            return Err("Request revision capacity reached (1000)".into());
        }
        let bytes = serde_json::to_vec_pretty(record).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err("Request record too large".into());
        }
        if cancel.is_cancelled() {
            return Err("Request-state operation cancelled before writing".into());
        }
        let directory = self.0.join(&record.request_id);
        fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
        let target = directory.join(format!("{:020}.json", record.revision));
        let temporary = directory.join(format!(
            "{:020}-{}-{}.pending",
            record.revision,
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|e| e.to_string())?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
        drop(file);
        // Revisions are immutable: Windows rename needs no replace-existing behavior.
        fs::rename(&temporary, &target).map_err(|e| e.to_string())?;
        Ok(())
    }
    fn view(&self, record: Record, cancel: &CancellationToken) -> Result<Value, String> {
        let selected = selection_digest(&record.request.selected);
        let mut artifacts = Vec::new();
        for artifact in &record.artifacts {
            if cancel.is_cancelled() {
                return Err("Request-state read cancelled".into());
            }
            let state = if artifact.selection_sha256 != selected {
                "stale_selection"
            } else {
                match read_bounded(&artifact.path, MAX_ARTIFACT_BYTES) {
                    Ok(bytes)
                        if bytes.len() as u64 == artifact.bytes
                            && digest(&bytes) == artifact.sha256 =>
                    {
                        "unchanged"
                    }
                    Ok(_) => "changed",
                    Err(_) => "missing_or_unreadable",
                }
            };
            artifacts.push(json!({"role":artifact.role,"path":artifact.path,"sha256":artifact.sha256,"bytes":artifact.bytes,"state":state}));
        }
        Ok(
            json!({"schema_version":1,"state":"saved","request_id":record.request_id,"revision":record.revision,"archived":record.archived,"request":record.request,"artifacts":artifacts,
            "execution_performed":false,"evidence_note":"Agent-authored progress. Unchanged hashes verify file identity, not subtitle synchronization, translation quality or execution completion. Resolve provider links again and query execution_status explicitly."}),
        )
    }
}
fn check_revision(record: &Record, expected: u64) -> Result<(), String> {
    if record.revision != expected {
        return Err(format!(
            "Revision conflict: expected {expected}, current {}. Re-read before updating",
            record.revision
        ));
    }
    Ok(())
}
fn read_bounded(path: &Path, max: u64) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("Not a regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > max {
        return Err("File exceeds bounded read limit".into());
    }
    Ok(bytes)
}
fn attach(
    inputs: Vec<ArtifactInput>,
    selected: &Option<Selection>,
    cancel: &CancellationToken,
) -> Result<Vec<Artifact>, String> {
    if inputs.len() > 32 {
        return Err("At most 32 artifacts".into());
    }
    let mut result = Vec::new();
    for input in inputs {
        if cancel.is_cancelled() {
            return Err("Artifact read cancelled".into());
        }
        if ![
            "search",
            "inspection",
            "subtitle",
            "reference_subtitle",
            "sync_result",
            "other",
        ]
        .contains(&input.role.as_str())
        {
            return Err("Unknown artifact role".into());
        }
        validate_path(&input.path)?;
        let bytes = read_bounded(&input.path, MAX_ARTIFACT_BYTES)?;
        result.push(Artifact {
            role: input.role,
            path: input.path,
            bytes: bytes.len() as u64,
            sha256: digest(&bytes),
            selection_sha256: selection_digest(selected),
        });
    }
    Ok(result)
}

fn refresh_artifacts(existing: &mut Vec<Artifact>, incoming: Vec<Artifact>) {
    for artifact in incoming {
        if let Some(previous) = existing.iter_mut().find(|previous| {
            previous.role == artifact.role && previous.path == artifact.path
        }) {
            *previous = artifact;
        } else {
            existing.push(artifact);
        }
    }
}

pub(crate) fn schema(search: Value, analysis: Value) -> Value {
    let selected = json!({"oneOf":[
        {"type":"object","properties":{"kind":{"const":"torrent"},"info_hash_v1":{"type":"string","pattern":"^[a-fA-F0-9]{40}$"},"file_id":{"type":"integer","minimum":0}},"required":["kind","info_hash_v1"],"additionalProperties":false},
        {"type":"object","properties":{"kind":{"const":"provider"},"service":{"type":"string","enum":["realdebrid","alldebrid","torbox","premiumize","debridlink","offcloud","easydebrid"]},"transfer_id":{"type":"string"},"file_id":{"type":"string"}},"required":["kind","service","transfer_id","file_id"],"additionalProperties":false},
        {"type":"object","properties":{"kind":{"const":"local"},"path":{"type":"string"}},"required":["kind","path"],"additionalProperties":false},
        {"type":"null"}
    ]});
    json!({"type":"object","properties":{
        "action":{"type":"string","enum":["create","read","update","archive","list"]},"request_id":{"type":"string","pattern":"^[a-f0-9]{32}$"},"expected_revision":{"type":"integer","minimum":1},
        "request":{"type":"object","properties":{"search":search,"analysis":analysis,"agent_stage":{"type":"string","enum":["planning","searching","selected","inspecting","subtitles","executing","completed","blocked"]},"selected":selected,"execution_job_ids":{"type":"array","maxItems":32,"items":{"type":"string"}}},"required":["search","analysis","agent_stage"],"additionalProperties":false},
        "attach_artifacts":{"type":"array","maxItems":32,"items":{"type":"object","properties":{"role":{"type":"string","enum":["search","inspection","subtitle","reference_subtitle","sync_result","other"]},"path":{"type":"string"}},"required":["role","path"],"additionalProperties":false}},
        "include_archived":{"type":"boolean"},"after_id":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100,"default":20}},"required":["action"],"additionalProperties":false,
        "description":"create: request; read: request_id; update: request_id + expected_revision + replacement request; archive: request_id + expected_revision; list: optional cursor/limit. attach_artifacts only create/update. Never stores credentials, signed URLs or full reports."})
}

#[cfg(test)]
mod tests {
    use super::*;
    fn spec(hash: &str) -> Value {
        json!({"search":{"query":"Work","sources":["nyaasi"]},"analysis":{"target":{"title":"Work","season":2,"episodes":{"start":1,"end":1}}},"agent_stage":"selected","selected":{"kind":"torrent","info_hash_v1":hash,"file_id":7}})
    }
    fn call(store: &Store, args: Value) -> Value {
        store.apply(args, &CancellationToken::new()).unwrap()
    }
    #[test]
    fn restart_revisions_artifact_changes_and_archive_preserve_user_files() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store(directory.path().join("requests"));
        let subtitle = directory.path().join("subtitle.srt");
        fs::write(&subtitle, b"original").unwrap();
        let request = spec(&"a".repeat(40));
        let first = call(
            &store,
            json!({"action":"create","request":request,"attach_artifacts":[{"role":"subtitle","path":subtitle}]}),
        );
        let id = &first["request_id"];
        assert_eq!(first["artifacts"][0]["state"], "unchanged");
        drop(store);
        let store = Store(directory.path().join("requests"));
        let read = call(&store, json!({"action":"read","request_id":id}));
        assert_eq!(read["revision"], 1);
        assert_eq!(read["execution_performed"], false);
        fs::write(&subtitle, b"changed").unwrap();
        assert_eq!(
            call(&store, json!({"action":"read","request_id":id}))["artifacts"][0]["state"],
            "changed"
        );
        fs::remove_file(&subtitle).unwrap();
        assert_eq!(
            call(&store, json!({"action":"read","request_id":id}))["artifacts"][0]["state"],
            "missing_or_unreadable"
        );
        fs::write(&subtitle, b"original").unwrap();
        let updated = call(
            &store,
            json!({"action":"update","request_id":id,"expected_revision":1,"request":spec(&"b".repeat(40))}),
        );
        assert_eq!(updated["revision"], 2);
        assert_eq!(updated["artifacts"][0]["state"], "stale_selection");
        let conflict = store
            .apply(
                json!({"action":"archive","request_id":id,"expected_revision":1}),
                &CancellationToken::new(),
            )
            .unwrap_err();
        assert!(conflict.contains("Revision conflict"));
        assert_eq!(
            call(
                &store,
                json!({"action":"archive","request_id":id,"expected_revision":2})
            )["archived"],
            true
        );
        assert!(
            call(&store, json!({"action":"list"}))["requests"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            call(&store, json!({"action":"list","include_archived":true}))["requests"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(fs::read(&subtitle).unwrap(), b"original");
        assert_eq!(
            fs::read_dir(store.0.join(id.as_str().unwrap()))
                .unwrap()
                .filter(|entry| entry
                    .as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|e| e == "json"))
                .count(),
            3
        );
    }
    #[test]
    fn corrupt_latest_is_not_silently_replaced_and_paths_are_bounded() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store(directory.path().join("requests"));
        let first = call(
            &store,
            json!({"action":"create","request":spec(&"a".repeat(40))}),
        );
        let id = first["request_id"].as_str().unwrap();
        let path = store.0.join(id).join("00000000000000000001.json");
        fs::write(&path, b"{").unwrap();
        assert!(
            store
                .apply(
                    json!({"action":"read","request_id":id}),
                    &CancellationToken::new()
                )
                .unwrap_err()
                .contains("Corrupt")
        );
        assert!(store.apply(json!({"action":"update","request_id":id,"expected_revision":1,"request":spec(&"b".repeat(40))}),&CancellationToken::new()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{");
        let healthy = call(&store, json!({"action":"create","request":spec(&"b".repeat(40))}));
        let listing = call(&store, json!({"action":"list"}));
        assert_eq!(listing["requests"][0]["request_id"], healthy["request_id"]);
        assert_eq!(listing["unreadable_records_encountered"], 1);
        for id in ["../outside", "A", "https://secret.example/"] {
            assert!(
                store
                    .apply(
                        json!({"action":"read","request_id":id}),
                        &CancellationToken::new()
                    )
                    .is_err()
            );
        }
        let mut request = spec(&"a".repeat(40));
        request["selected"] = json!({"kind":"provider","service":"torbox","transfer_id":"https://signed.example/key","file_id":"1"});
        assert!(
            store
                .apply(
                    json!({"action":"create","request":request}),
                    &CancellationToken::new()
                )
                .is_err()
        );
    }

    #[test]
    fn reattaching_a_subtitle_refreshes_its_evidence_and_rearchiving_keeps_revision() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store(directory.path().join("requests"));
        let subtitle = directory.path().join("subtitle.srt");
        let request = spec(&"a".repeat(40));
        let attachment = json!([{"role":"subtitle","path":subtitle}]);
        fs::write(&subtitle, b"before").unwrap();
        let created = call(&store, json!({"action":"create","request":request,"attach_artifacts":attachment}));
        let id = &created["request_id"];
        fs::write(&subtitle, b"after").unwrap();
        let updated = call(&store, json!({"action":"update","request_id":id,"expected_revision":1,
            "request":request,"attach_artifacts":attachment}));
        assert_eq!(updated["artifacts"].as_array().unwrap().len(), 1);
        assert_eq!(updated["artifacts"][0]["state"], "unchanged");
        assert_ne!(updated["artifacts"][0]["sha256"], created["artifacts"][0]["sha256"]);
        let archived = call(&store, json!({"action":"archive","request_id":id,"expected_revision":2}));
        let repeated = call(&store, json!({"action":"archive","request_id":id,"expected_revision":3}));
        assert_eq!(archived["revision"], repeated["revision"]);
    }
    #[test]
    fn concurrent_updates_commit_once_and_busy_store_is_explicit() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("requests");
        let store = Store(root.clone());
        let first = call(
            &store,
            json!({"action":"create","request":spec(&"a".repeat(40))}),
        );
        let id = first["request_id"].as_str().unwrap().to_owned();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let root = root.clone();
                let id = id.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    Store(root).apply(
                        json!({"action":"archive","request_id":id,"expected_revision":1}),
                        &CancellationToken::new(),
                    )
                })
            })
            .collect();
        barrier.wait();
        let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert_eq!(
            call(&store, json!({"action":"read","request_id":id}))["revision"],
            2
        );
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.join("store.lock"))
            .unwrap();
        lock.lock().unwrap();
        assert!(
            store
                .apply(json!({"action":"list"}), &CancellationToken::new())
                .unwrap_err()
                .contains("busy")
        );
    }
}
