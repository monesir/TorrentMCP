//! Run only the synchronization and mux stages selected in the watcher request.
use super::{resolve, storage, update};
use crate::execution::ExecutionBridge;
use crate::media::subtitles::{SubtitleExtractRequest, extract_subtitle};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Postprocessing {
    embedded_reference: Option<Value>,
    sync_jobs: Vec<Value>,
    mux_request: Option<Value>,
    allow_unverified_mux: bool,
    runtime: Option<Runtime>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Runtime {
    python: PathBuf,
    skill: PathBuf,
    ffprobe: PathBuf,
}

impl Postprocessing {
    pub(super) fn parse(
        args: &Map<String, Value>,
        target: &Path,
        bridge: &ExecutionBridge,
        ffprobe: &Path,
    ) -> Result<Self, String> {
        let sync_jobs = match args.get("sync_jobs") {
            None => Vec::new(),
            Some(value) => value
                .as_array()
                .filter(|jobs| jobs.len() <= 8)
                .cloned()
                .ok_or("sync_jobs must contain up to eight explicit subtitle operations")?,
        };
        let allow_unverified_mux = args
            .get("allow_unverified_mux")
            .map_or(Some(false), Value::as_bool)
            .ok_or("allow_unverified_mux must be boolean")?;
        let mux_request = args
            .get("mux_request")
            .filter(|value| !value.is_null())
            .cloned();
        let mut plan = Self {
            embedded_reference: args.get("embedded_reference").cloned(),
            sync_jobs,
            mux_request,
            allow_unverified_mux,
            runtime: None,
        };
        if plan.requested() {
            plan.runtime = Some(Runtime {
                python: bridge.python.clone(),
                skill: std::path::absolute(&bridge.skill_directory)
                    .map_err(|_| "Invalid watcher skill path")?,
                ffprobe: std::path::absolute(ffprobe)
                    .map_err(|_| "Invalid watcher ffprobe path")?,
            });
        }
        if let Some(reference) = &plan.embedded_reference
            && let Some(output) = absolute(&reference["output_path"])
        {
            // Normalize an explicit repeat of the shared output path before
            // the sync validator checks inputs that must already exist.
            let expected = path_key(output)?;
            for job in &mut plan.sync_jobs {
                let Some(path) = job.get("reference_subtitle_path") else {
                    continue;
                };
                if !absolute(path).is_some_and(|path| path_key(path).as_ref() == Ok(&expected)) {
                    return Err("Sync reference path must match embedded_reference.output_path".into());
                }
                job.as_object_mut().expect("sync job with reference field").remove("reference_subtitle_path");
            }
        }
        plan.validate(target)?;
        Ok(plan)
    }

    pub(super) fn requested(&self) -> bool {
        self.embedded_reference.is_some() || !self.sync_jobs.is_empty() || self.mux_request.is_some()
    }

    pub(super) fn validate(&self, target: &Path) -> Result<(), String> {
        if self.sync_jobs.len() > 8 {
            return Err("sync_jobs must contain up to eight explicit subtitle operations".into());
        }
        if self.requested()
            && !self.runtime.as_ref().is_some_and(|runtime| {
                !runtime.python.as_os_str().is_empty()
                    && runtime.skill.is_absolute()
                    && runtime.ffprobe.is_absolute()
            })
        {
            return Err("Missing watcher execution paths".into());
        }
        let mut outputs = HashSet::new();
        let target_key = path_key(target)?;
        if let Some(reference) = &self.embedded_reference {
            let request = extraction_request(reference, target, 30)?;
            request.validate().map_err(|error| error.to_string())?;
            let output = path_key(&request.output_path)?;
            if output == target_key {
                return Err("Embedded reference output must differ from the downloaded file".into());
            }
            outputs.insert(output);
        }
        for job in &self.sync_jobs {
            let fields = [
                "subtitle_path",
                "output_path",
                "reference_subtitle_path",
                "reference_stream",
                "tool",
            ];
            if !job.as_object().is_some_and(|map| {
                map.contains_key("subtitle_path")
                    && map.contains_key("output_path")
                    && map.keys().all(|key| fields.contains(&key.as_str()))
            }) {
                return Err("Each sync job needs subtitle_path and NEW output_path".into());
            }
            for field in ["subtitle_path", "output_path", "reference_subtitle_path"] {
                if job
                    .get(field)
                    .is_some_and(|value| absolute(value).is_none())
                {
                    return Err("Watcher subtitle paths must be absolute".into());
                }
            }
            if self.embedded_reference.is_some()
                && (job.get("reference_subtitle_path").is_some() || job.get("reference_stream").is_some())
            {
                return Err("Sync jobs use the explicit shared embedded reference; omit other reference fields".into());
            }
            let full = sync_arguments(job, target, 540);
            crate::media::subtitles::validate_watch_sync(&full)?;
            let output =
                path_key(absolute(&job["output_path"]).expect("validated absolute output"))?;
            if output == target_key {
                return Err("Sync output must be distinct from the downloaded file".into());
            }
            if !outputs.insert(output) {
                return Err("Sync output paths must be distinct".into());
            }
        }
        if let Some(mux) = &self.mux_request {
            validate_mux(mux, &outputs, &target_key)?;
        }
        Ok(())
    }

    pub(super) async fn run(
        &self,
        config: &Path,
        id: &str,
        target: &Path,
        deadline: Instant,
        result: &mut Value,
    ) -> Result<String, String> {
        if !self.requested() {
            return Ok("completed".into());
        }
        let spec = self
            .runtime
            .as_ref()
            .ok_or("Missing watcher execution paths")?;
        let bridge = ExecutionBridge {
            skill_directory: spec.skill.clone(),
            python: spec.python.clone(),
        };
        let cancel = CancellationToken::new();
        let deadline_signal = cancel.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
            deadline_signal.cancel();
        });
        let outcome=async {
            let reference = if let Some(options) = &self.embedded_reference {
                let seconds = remaining(deadline, 30, "Watcher deadline expired before extracting reference")?;
                let request = extraction_request(options, target, seconds)?;
                let path = request.output_path.clone();
                update(config, id, result, "extracting_reference")?;
                let report = Box::pin(extract_subtitle(
                    request, &crate::torrent::TorrentRuntime::bundled(), None, cancel.clone(),
                )).await.map_err(|error| error.to_string())?;
                let state = report["state"].as_str().unwrap_or("failed");
                if state != "completed" {
                    let outcome = if state == "needs_selection" { "needs_selection" } else { "failed" };
                    result["subtitle_reference"] = report;
                    return Ok(outcome.to_owned());
                }
                result["subtitle_reference"] = report;
                Some(path)
            } else {
                None
            };
            let mut synced=Vec::new();
            for job in &self.sync_jobs {
                let seconds=remaining(deadline,540,"Watcher deadline expired before synchronization")?;
                result["sync_results"]=json!(synced);
                update(config,id,result,"synchronizing")?;
                let mut args=sync_arguments(job,target,seconds);
                if let Some(reference) = &reference {
                    args.as_object_mut().expect("validated sync fields").remove("video_path");
                    args["reference_subtitle_path"] = json!(reference);
                }
                let sync=strip_envelope(Box::pin(bridge.call("subtitle_sync",args,&spec.ffprobe,cancel.clone())).await);
                let success=sync["success"]==true;
                synced.push(sync);
                result["sync_results"]=json!(synced);
                if !success {
                    result["error"]=json!({"code":"sync_failed","message":"Selected subtitle could not be adjusted; inputs preserved"});
                    return Ok("failed".to_owned());
                }
            }
            let Some(mux)=&self.mux_request else {return Ok("completed".to_owned());};
            if !self.allow_unverified_mux && synced.iter().any(|row|row["verification"]["verdict"]!="compatible_samples") {
                result["reason"]=json!("Timing evidence insufficient; no mux performed");
                return Ok("needs_verification".to_owned());
            }
            let seconds=remaining(deadline,1800,"Watcher deadline expired before muxing")?;
            update(config,id,result,"muxing")?;
            let mut args=mux.clone();
            args["video_path"]=json!(target);
            args["timeout_seconds"]=json!(seconds);
            let merged=strip_envelope(Box::pin(bridge.call("media_mux",args,&spec.ffprobe,cancel.clone())).await);
            let state=merged["state"].as_str().unwrap_or("failed").to_owned();
            result["mux_result"]=merged;
            Ok::<String,String>(state)
        }.await;
        timer.abort();
        outcome
    }
}

fn extraction_request(value: &Value, target: &Path, seconds: u64) -> Result<SubtitleExtractRequest, String> {
    let fields = value.as_object().filter(|fields| fields.keys().all(|field| {
        matches!(field.as_str(), "stream_index" | "tagged_language" | "output_path")
    })).ok_or("embedded_reference requires an exact stream or language selector and a new output path")?;
    let output = fields.get("output_path").and_then(absolute)
        .ok_or("embedded_reference.output_path must be an absolute path")?;
    let mut request = value.clone();
    request["source"] = json!({"kind":"media","input":{"kind":"local_file","path":target}});
    request["output_path"] = json!(output);
    request["limits"] = json!({"timeout_seconds":seconds,"max_read_bytes":33554432});
    serde_json::from_value(request).map_err(|error| error.to_string())
}

fn absolute(value: &Value) -> Option<&Path> {
    value
        .as_str()
        .filter(|text| !text.contains('\0'))
        .map(Path::new)
        .filter(|path| path.is_absolute())
}

fn path_key(path: &Path) -> Result<String, String> {
    resolve(path).map(|path| storage::display_path(&path).to_lowercase())
}

fn sync_arguments(job: &Value, target: &Path, seconds: u64) -> Value {
    let mut request = job.clone();
    if job.get("reference_subtitle_path").is_none() {
        request["video_path"] = json!(target);
    }
    request["timeout_seconds"] = json!(seconds);
    request
}

fn validate_mux(
    mux: &Value,
    sync_outputs: &HashSet<String>,
    target_key: &str,
) -> Result<(), String> {
    let fields = [
        "output_path",
        "subtitles",
        "working_directories",
        "on_insufficient_space",
    ];
    if !mux.as_object().is_some_and(|map| {
        map.contains_key("output_path")
            && map.contains_key("subtitles")
            && map.keys().all(|key| fields.contains(&key.as_str()))
    }) {
        return Err("mux_request needs explicit output_path and subtitle records".into());
    }
    let output = absolute(&mux["output_path"])
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"))
                && path.parent().is_some_and(Path::is_dir)
                && path
                    .symlink_metadata()
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        })
        .ok_or("Mux output must be a NEW absolute MKV")?;
    let output_key = path_key(output)?;
    if output_key == target_key {
        return Err("Mux output must be distinct from the downloaded file".into());
    }
    if sync_outputs.contains(&output_key) {
        return Err("Mux output must be distinct from sync outputs".into());
    }
    let subtitles = mux["subtitles"]
        .as_array()
        .filter(|items| (1..=8).contains(&items.len()))
        .ok_or("Select 1..8 exact mux subtitle records")?;
    for item in subtitles {
        if !item.as_object().is_some_and(|map| {
            map.contains_key("path")
                && map.contains_key("language")
                && map
                    .keys()
                    .all(|key| ["path", "language", "title"].contains(&key.as_str()))
        }) {
            return Err("Invalid mux subtitle record".into());
        }
        let path = absolute(&item["path"])
            .filter(|_| {
                item["language"].as_str().is_some_and(|tag| {
                    (2..=3).contains(&tag.len())
                        && tag.bytes().all(|byte| byte.is_ascii_lowercase())
                })
            })
            .ok_or("Mux subtitle paths must be absolute with ISO language tags")?;
        if !path.is_file() && !sync_outputs.contains(&path_key(path)?) {
            return Err("Mux subtitles must exist or be explicit sync outputs".into());
        }
        if item.get("title").is_some_and(|value| {
            !value
                .as_str()
                .is_some_and(|title| !title.bytes().any(|byte| byte < 32))
        }) {
            return Err("Invalid subtitle title".into());
        }
    }
    if mux
        .get("on_insufficient_space")
        .is_some_and(|value| !matches!(value.as_str(), Some("fail" | "sidecar")))
    {
        return Err("on_insufficient_space must be fail or sidecar".into());
    }
    if mux.get("working_directories").is_some_and(|value| {
        !value.as_array().is_some_and(|dirs| {
            dirs.len() <= 32 && dirs.iter().all(|d| absolute(d).is_some_and(Path::is_dir))
        })
    }) {
        return Err("working_directories must be existing absolute directories".into());
    }
    Ok(())
}

fn remaining(deadline: Instant, cap: u64, message: &str) -> Result<u64, String> {
    let seconds = deadline
        .saturating_duration_since(Instant::now())
        .as_secs()
        .min(cap);
    (seconds > 0)
        .then_some(seconds)
        .ok_or_else(|| message.to_owned())
}

fn strip_envelope(mut result: Value) -> Value {
    if let Some(object) = result.as_object_mut() {
        for key in ["schema_version", "operation", "job_id"] {
            object.remove(key);
        }
    }
    result
}
