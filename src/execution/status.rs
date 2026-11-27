//! Read durable local job results without starting an interpreter.
//! Provider-preparation states retain their existing live-provider refresh path.
use serde_json::{Map, Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

const MAX_RECORD_BYTES: u64 = 8 * 1024 * 1024;

fn config_directory() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("TORRENTX_CONFIG_DIR") {
        return Some(path.into());
    }
    // An unusual home setup falls through to Python's Path.home(), preserving
    // its platform-specific resolution rather than inventing another location.
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
    Some(PathBuf::from(home).join(".gemini/config"))
}

pub(super) async fn read(
    arguments: &Map<String, Value>,
    cancel: CancellationToken,
) -> Option<Value> {
    let directory = config_directory()?;
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Some(json!({"state":"cancelled"})),
        result = tokio::time::timeout(Duration::from_secs(120), read_in(&directory, arguments)) =>
            result.unwrap_or_else(|_| Some(json!({"schema_version":1,"state":"executor_timeout","side_effects_unknown":true}))),
    }
}

async fn read_in(directory: &Path, arguments: &Map<String, Value>) -> Option<Value> {
    if arguments.len() != 1 {
        return None;
    }
    let id = arguments.get("job_id")?.as_str()?;
    if id.len() != 32 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let file = tokio::fs::File::open(
        directory
            .join("torrentx-execution")
            .join(format!("{id}.json")),
    )
    .await
    .ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return None;
    }
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    let record: Value = serde_json::from_slice(bytes).ok()?;
    let mut result = record.get("result")?.as_object()?.clone();
    let state = result.get("state")?.as_str()?;
    if result.get("remote_host").is_some() && matches!(state, "submitted" | "submission_unknown") {
        return None;
    }
    if result.get("remote_auto_wait").and_then(Value::as_bool) != Some(true)
        && matches!(
        state,
        "waiting_provider" | "needs_selection" | "provider_ready" | "cache_miss"
    ) && result
        .get("transfer_id")
        .is_some_and(|value| !value.is_null())
    {
        return None;
    }
    // Every read reopens the atomic result file: a watcher can replace a
    // scheduled/running receipt with completion while this MCP stays alive.
    result.insert("job_id".into(), json!(id));
    result.entry("schema_version").or_insert(json!(1));
    result.entry("operation").or_insert(json!("status"));
    Some(Value::Object(result))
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
    async fn submitted_remote_jobs_require_live_status() {
        let dir = tempfile::tempdir().unwrap();
        for state in ["submitted", "submission_unknown"] {
            store(dir.path(), json!({"state":state,"remote_host":"media-host"}));
            assert!(
                read_in(dir.path(), &arguments(&"a".repeat(32)))
                    .await
                    .is_none()
            );
        }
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
            read_in(dir.path(), &arguments(&id)).await.unwrap()["state"],
            "scheduled"
        );
        store(
            dir.path(),
            json!({"state":"completed","completion_confirmed":true,"details":{"bytes":123},"job_id":"stale"}),
        );
        assert_eq!(
            read_in(dir.path(), &arguments(&id)).await.unwrap(),
            json!({"schema_version":1,"operation":"status","state":"completed","completion_confirmed":true,"details":{"bytes":123},"job_id":id})
        );
    }

    #[tokio::test]
    async fn cloud_preparation_delegates_to_existing_refresh_without_returning_stale_data() {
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
            assert!(
                read_in(dir.path(), &arguments(&"a".repeat(32)))
                    .await
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn invalid_missing_malformed_and_oversize_records_keep_legacy_error_handling() {
        let dir = tempfile::tempdir().unwrap();
        for id in ["../private", "AAAA", &"b".repeat(32)] {
            assert!(read_in(dir.path(), &arguments(id)).await.is_none());
        }
        let path = store(dir.path(), json!({"state":"failed"}));
        std::fs::write(&path, b"malformed").unwrap();
        assert!(
            read_in(dir.path(), &arguments(&"a".repeat(32)))
                .await
                .is_none()
        );
        std::fs::File::create(path)
            .unwrap()
            .set_len(MAX_RECORD_BYTES + 1)
            .unwrap();
        assert!(
            read_in(dir.path(), &arguments(&"a".repeat(32)))
                .await
                .is_none()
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
            read_in(dir.path(), &request).await.unwrap()["error"]["message"],
            "خطأ"
        );
        request.insert("unknown".into(), json!(true));
        assert!(read_in(dir.path(), &request).await.is_none());
    }
}
