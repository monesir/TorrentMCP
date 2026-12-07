//! Execute only the operations explicitly selected by the agent.
pub(crate) mod local_job;
pub(crate) mod followups;
pub use followups::{FollowupKind, run_followup};
pub(crate) mod media_tools;
mod status;
mod tv_playback;
mod torrentio_registry;
mod torrentio_discovery;
mod subtitle_search;
mod subtitle_download;
mod local_paths;
#[cfg(windows)]
mod aria2_completion;
#[cfg(windows)]
pub use aria2_completion::run as run_aria2_worker;
#[cfg(windows)]
mod direct_download;
#[cfg(windows)]
pub(crate) mod selected_torrent;
#[cfg(windows)]
pub use selected_torrent::run as run_torrent_download_worker;
#[cfg(windows)]
mod remote_download;
#[cfg(windows)]
pub use remote_download::run as run_remote_download_worker;
#[cfg(windows)]
mod playback;
#[cfg(windows)]
mod media_mux;
#[cfg(windows)]
mod windows_process;
pub(crate) mod provider_files;
#[cfg(windows)]
mod storage;
#[cfg(windows)]
mod watch;
#[cfg(windows)]
pub use watch::run_worker as run_watch_worker;
#[cfg(windows)]
pub mod episode_monitor;
use crate::{
    SearchError,
    media::{
        MediaInput, MediaInspectionLimits, MediaInspectionRequest, StreamSelection, inspect_media,
        inspection_cache::InspectionCache, validate_inspection_parameters,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::{Path, PathBuf}, time::Instant};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct ExecutionBridge {
    pub python: PathBuf,
    pub skill_directory: PathBuf,
}

pub const TOOLS: &[&str] = &[
    "provider_files",
    "monitor_manage",
    "storage",
    "subtitle_deduplicate",
    "media_mux",
    "download_watch",
    "subtitle_repair_encoding",
    "subtitle_shift",
    "download",
    "play",
    "subtitle_search",
    "subtitle_download",
    "subtitle_sync",
    "execution_status",
    "torrentio_streams",
    "inspect_stream",
    "compare_stream_subtitles",
    "play_on_tv",
];

fn failure(code: &str, message: &str) -> Value {
    json!({"schema_version":1, "state":"failed", "error":{"code":code,"message":message}})
}

impl ExecutionBridge {
    #[cfg(any(test, not(windows)))]
    async fn run_legacy_executor(
        &self,
        script: &str,
        request: Value,
        cancel: CancellationToken,
        seconds: u64,
    ) -> Value {
        self.run_executor(script, request, cancel, seconds, None).await
    }

    async fn run_executor(
        &self,
        script: &str,
        request: Value,
        cancel: CancellationToken,
        seconds: u64,
        profile: Option<&Path>,
    ) -> Value {
        let path = self.skill_directory.join(script);
        if !path.is_file() {
            return failure(
                "executor_unavailable",
                "Bundle skills/torrentx beside torrentx, or set TORRENTX_SKILL_DIR to that directory",
            );
        }
        let mut command = Command::new(&self.python);
        command
            // Embedded Python's _pth omits the script directory. Bootstrap it
            // explicitly so sibling modules work in the portable package too.
            .arg("-c")
            .arg("import runpy,sys; from pathlib import Path; p=sys.argv[1]; sys.argv=[p]; sys.path.insert(0,str(Path(p).resolve().parent)); runpy.run_path(p,run_name='__main__')")
            .arg(&path)
            .env("PYTHONIOENCODING", "utf-8")
            .env("TORRENTX_BRIDGE_PRIOR_SYNC_MS", "0")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(profile) = profile {
            command.env("TORRENTX_CONFIG_DIR", profile);
        }
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        if cancel.is_cancelled() {
            return json!({"state":"cancelled"});
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(_) => {
                return failure(
                    "python_unavailable",
                    "Set --python to Python with the skill's dependencies installed",
                );
            }
        };
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let response_limit = 8 * 1024 * 1024;
        let work = async {
            let payload = serde_json::to_vec(&request).map_err(std::io::Error::other)?;
            stdin.write_all(&payload).await?;
            stdin.shutdown().await?;
            drop(stdin);
            let mut bytes = Vec::new();
            stdout
                .take(response_limit as u64 + 1)
                .read_to_end(&mut bytes)
                .await?;
            if bytes.len() > response_limit {
                return Err(std::io::Error::other(
                    "Executor response exceeds its byte limit",
                ));
            }
            let status = child.wait().await?;
            Ok::<_, std::io::Error>((bytes, status))
        };
        let output = tokio::select! {
            _ = cancel.cancelled() => Err("cancelled"),
            result = tokio::time::timeout(Duration::from_secs(seconds), work) => match result {
                Err(_) => Err("executor_timeout"), Ok(result) => Ok(result),
            },
        };
        // A synchronization engine may itself own ffmpeg. Reap that tree before
        // killing its Python parent on cancellation/deadline (downloaders keep
        // their separately authorized detached-launch behavior).
        #[cfg(windows)]
        if script == "ai_assistant.py"
            && matches!(request["operation"].as_str(), Some("subtitle_sync" | "media_mux"))
            && output.is_err()
            && let Some(pid) = child.id()
        {
            let mut cleanup = Command::new("taskkill");
            cleanup
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .creation_flags(0x08000000)
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = tokio::time::timeout(Duration::from_secs(15), cleanup.status()).await;
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
        match output {
            Err(code) => json!({"schema_version":1,"state":code,"side_effects_unknown":true}),
            Ok(Err(_)) => failure(
                "executor_io_failed",
                "Local executor failed to return a bounded response",
            ),
            Ok(Ok((bytes, status))) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(value)
                    if value.is_object()
                        && value.get("state").and_then(Value::as_str).is_some()
                        && (status.success()
                            || matches!(value["state"].as_str(), Some("failed" | "partial"))) =>
                {
                    value
                }
                _ => failure(
                    "executor_protocol_failed",
                    "Local executor returned no valid JSON result; check installed skill dependencies",
                ),
            },
        }
    }

    pub async fn call(
        &self,
        tool: &str,
        arguments: Value,
        ffprobe: &Path,
        cancel: CancellationToken,
    ) -> Value {
        self.call_with_stream_profile(tool,arguments,ffprobe,cancel,None).await
    }

    async fn run_compatible_operation(
        &self,
        operation: &str,
        mut arguments: Value,
        cancel: CancellationToken,
        profile: Option<&Path>,
    ) -> Value {
        arguments["operation"] = json!(operation);
        arguments["schema_version"] = json!(1);
        self.run_executor("ai_assistant.py", arguments, cancel, 120, profile).await
    }

    async fn call_with_stream_profile(
        &self, tool:&str, mut arguments:Value, ffprobe:&Path, cancel:CancellationToken,
        stream_profile:Option<&Path>,
    ) -> Value {
        let Some(object) = arguments.as_object() else {
            return failure("invalid_request", "Arguments must be an object");
        };
        if object.contains_key("operation") || object.contains_key("schema_version") {
            return failure(
                "invalid_request",
                "MCP supplies operation and schema_version; omit both fields",
            );
        }
        // Keep this optional I/O future off the shared dispatch frame, which
        // also sits inside deep CLI inspection futures on Windows's main stack.
        if tool == "execution_status" {
            let mut fields = object.clone();
            let wait_ms = match status::take_wait_ms(&mut fields) {
                Ok(ms) => ms,
                Err(error) => return failure("invalid_request", error),
            };
            let started = tokio::time::Instant::now();
            let receipt = Box::pin(status::wait_for_receipt(
                &fields, stream_profile, wait_ms, cancel.clone(),
            )).await;
            if status::requires_remote_poll(&receipt) {
                let remaining = std::time::Duration::from_millis(wait_ms)
                    .saturating_sub(started.elapsed()).as_millis() as u64;
                #[cfg(windows)]
                {
                    return Box::pin(remote_download::poll(
                        stream_profile, fields["job_id"].as_str().unwrap_or_default(),
                        fields.get("view").unwrap_or(&Value::Null), remaining,
                    )).await;
                }
                #[cfg(not(windows))]
                {
                    if remaining > 0 {
                        fields.insert("wait_ms".into(), json!(remaining));
                    }
                    return Box::pin(self.run_compatible_operation("status", Value::Object(fields), cancel, stream_profile)).await;
                }
            }
            return receipt;
        }
        #[cfg(windows)]
        if tool == "storage" {
            return Box::pin(storage::execute(arguments, cancel)).await;
        }
        #[cfg(windows)]
        if tool == "download_watch" {
            return Box::pin(self.watch_with_wait(object.clone(), ffprobe, stream_profile, cancel)).await;
        }
        #[cfg(windows)]
        if tool == "download" && object.contains_key("on_completion") {
            return Box::pin(self.download_with_completion(object.clone(), ffprobe, stream_profile, cancel)).await;
        }
        if tool == "subtitle_shift" {
            return crate::media::subtitles::execute_shift(arguments, cancel).await;
        }
        if let Some(operation) = match tool {
            "subtitle_repair_encoding" => Some("subtitle_repair_encoding"),
            "subtitle_deduplicate" => Some("subtitle_deduplicate"),
            _ => None,
        } {
            return crate::media::subtitles::execute_local_text(operation, arguments, cancel).await;
        }
        if tool == "play_on_tv" {
            return Box::pin(tv_playback::execute(arguments, stream_profile, cancel)).await;
        }
        if tool == "provider_files" {
            return Box::pin(provider_files::catalog(arguments, cancel)).await;
        }
        if tool == "inspect_stream" {
            return self.inspect(arguments, ffprobe, cancel,stream_profile).await;
        }
        if tool == "compare_stream_subtitles" {
            return self
                .compare_stream_subtitles(arguments, ffprobe, cancel,stream_profile)
                .await;
        }
        if tool == "download" && arguments["download"].get("remote_host").is_some() {
            #[cfg(windows)]
            return Box::pin(remote_download::submit(arguments, stream_profile, cancel)).await;
            #[cfg(not(windows))]
            return Box::pin(self.remote_download_with_wait(arguments, stream_profile, cancel)).await;
        }
        if tool == "monitor_manage" {
            #[cfg(windows)]
            return Box::pin(episode_monitor::manage(arguments, stream_profile, cancel)).await;
            #[cfg(not(windows))]
            return Box::pin(self.run_compatible_operation(tool, arguments, cancel, stream_profile)).await;
        }
        #[cfg(windows)]
        if tool == "download" {
            return Box::pin(direct_download::download(&arguments, stream_profile, cancel)).await;
        }
        #[cfg(windows)]
        if tool == "play" {
            return Box::pin(playback::play(&arguments, stream_profile, cancel)).await;
        }
        #[cfg(windows)]
        if tool == "media_mux" {
            return Box::pin(media_mux::execute(arguments, ffprobe, &self.skill_directory, stream_profile, cancel)).await;
        }
        if tool == "subtitle_download" {
            return Box::pin(subtitle_download::download(arguments, stream_profile, cancel)).await;
        }
        if tool == "subtitle_search" {
            return Box::pin(subtitle_search::search(arguments, stream_profile, cancel)).await;
        }
        let object = arguments.as_object_mut().expect("validated arguments object");
        if tool == "torrentio_streams" {
            let verify_cache = match object.remove("verify_torbox_cache") {
                None => false,
                Some(Value::Bool(value)) => value,
                _ => return failure("invalid_request", "verify_torbox_cache must be boolean"),
            };
            let filters = match object.remove("filters").map(crate::torrentio::TorrentioFilters::parse).transpose() {
                Ok(value) => value,
                Err(error) => return failure("invalid_request", &error.to_string()),
            };
            if filters.as_ref().is_some_and(crate::torrentio::TorrentioFilters::requires_movie)
                && arguments["media_type"] != "movie"
            {
                return failure("invalid_request", "movie_identity requires media_type=movie");
            }
            let limit = match torrentio_discovery::limit(&arguments) {
                Ok(limit) => limit,
                Err((_, message)) if filters.is_some() => return failure("invalid_request", message),
                Err(error) => return torrentio_registry::response(tool, Err(error)),
            };
            let data = if arguments.get("indexers").is_some() {
                Box::pin(torrentio_discovery::discover_indexers(arguments, stream_profile, &cancel)).await
            } else {
                Box::pin(torrentio_discovery::discover(arguments, filters.is_some(), stream_profile, &cancel)).await
            };
            return self.finish_torrentio_discovery(data, filters, limit, cancel, stream_profile, verify_cache).await;
        }
        if tool == "subtitle_sync" {
            let started = Instant::now();
            if object.contains_key("reference_subtitle_path")
                && let Some(result) = Box::pin(crate::media::subtitles::try_native_sync(object, &cancel)).await
            {
                return result;
            }
            let profile = stream_profile.map(Path::to_path_buf).or_else(status::config_directory);
            return Box::pin(crate::media::subtitles::execute_sync(
                arguments, &self.skill_directory, &self.python, ffprobe, profile, cancel, started.elapsed(),
            )).await;
        }
        #[cfg(not(windows))]
        if matches!(tool, "download" | "play" | "storage" | "media_mux" | "download_watch") {
            object.insert("schema_version".into(), json!(1));
            object.insert("operation".into(), json!(tool));
            let seconds = match tool {
                "media_mux" => arguments["timeout_seconds"].as_u64().unwrap_or(300).min(1800) + 20,
                _ => 120,
            };
            return self.run_legacy_executor("ai_assistant.py", arguments, cancel, seconds).await;
        }
        failure("invalid_request", "Choose one supported operation")
    }

    #[cfg(not(windows))]
    async fn remote_download_with_wait(
        &self,
        args: Value,
        profile: Option<&Path>,
        cancel: CancellationToken,
    ) -> Value {
        let wait_ms = args["download"]["remote_wait_ms"].as_u64()
            .filter(|wait| *wait <= status::MAX_WAIT_MS).unwrap_or(0);
        let started = tokio::time::Instant::now();
        let submitted = self.run_compatible_operation("download", args, cancel.clone(), profile).await;
        let Some(id) = submitted["job_id"].as_str().filter(|_| {
            submitted["state"] == "waiting_provider" && submitted["remote_auto_wait"] == true
        }) else {
            return submitted;
        };
        let remaining = std::time::Duration::from_millis(wait_ms)
            .saturating_sub(started.elapsed()).as_millis() as u64;
        if remaining == 0 {
            return submitted;
        }
        let fields = serde_json::Map::from_iter([("job_id".into(), json!(id))]);
        // The existing coordinator owns provider polling and remote submission.
        // Observe that same durable job without starting a second transfer.
        let mut latest = status::wait_for_receipt(&fields, profile, remaining, cancel).await;
        if latest["job_id"] != id {
            return submitted;
        }
        latest["operation"] = json!("download");
        latest
    }

    #[cfg(windows)]
    async fn watch_with_wait(
        &self,
        mut fields: serde_json::Map<String, Value>,
        ffprobe: &Path,
        stream_profile: Option<&Path>,
        cancel: CancellationToken,
    ) -> Value {
        let wait_ms = match status::take_wait_ms(&mut fields) {
            Ok(ms) => ms,
            Err(error) => return failure("invalid_request", error),
        };
        let scheduled = Box::pin(watch::start(Value::Object(fields), self.clone(), ffprobe.to_path_buf(),
            stream_profile.map(Path::to_path_buf), cancel.clone())).await;
        let job_id = match scheduled["state"].as_str() {
            Some("scheduled") => scheduled["job_id"].as_str(),
            Some("already_scheduled") => scheduled["watch_job_id"].as_str(),
            _ => None,
        };
        if let Some(job_id) = job_id.filter(|_| wait_ms > 0) {
            let mut fields = serde_json::Map::new();
            fields.insert("job_id".into(), json!(job_id));
            let mut result = Box::pin(status::wait_for_receipt(
                &fields, stream_profile, wait_ms, cancel,
            )).await;
            if result["job_id"].is_null() {
                result["job_id"] = json!(job_id);
            }
            if scheduled["state"] == "already_scheduled" {
                result["reused_existing_watch"] = json!(true);
            }
            return result;
        }
        return scheduled;
    }

    #[cfg(windows)]
    async fn download_with_completion(
        &self,
        mut fields: serde_json::Map<String, Value>,
        ffprobe: &Path,
        stream_profile: Option<&Path>,
        cancel: CancellationToken,
    ) -> Value {
        let Some(Value::Object(mut plan)) = fields.remove("on_completion") else {
            return failure("invalid_request", "on_completion requires an explicit watcher plan");
        };
        if plan.contains_key("download_job_id") || plan.contains_key("target_path") {
            return failure("invalid_request", "on_completion derives the download receipt and target");
        }
        let wait_ms = match status::take_wait_ms(&mut plan) {
            Ok(ms) => ms,
            Err(error) => return failure("invalid_request", error),
        };
        let args = Value::Object(fields);
        let target = match direct_download::planned_aria2_target(&args) {
            Ok(target) => target,
            Err(error) => return failure("invalid_request", error),
        };
        plan.insert("target_path".into(), json!(target));
        // Validate the entire follow-up before launching aria2. The real receipt
        // replaces this syntactically valid ID immediately after submission.
        plan.insert("download_job_id".into(), json!("00000000000000000000000000000000"));
        if let Err(error) = watch::validate_plan(&plan, self, ffprobe) {
            return failure("invalid_request", &error);
        }
        let mut download = Box::pin(direct_download::download(&args, stream_profile, cancel.clone())).await;
        let Some(download_id) = download["job_id"].as_str().filter(|_| download["state"] == "submitted") else {
            return download;
        };
        let download_id = download_id.to_owned();
        plan.insert("download_job_id".into(), json!(download_id));
        plan.insert("wait_ms".into(), json!(wait_ms));
        let watcher = Box::pin(self.watch_with_wait(plan, ffprobe, stream_profile, cancel)).await;
        let state = match watcher["state"].as_str() {
            Some("failed" | "cancelled") | None => "partial",
            Some(state) => state,
        };
        let watcher_id = watcher["watch_job_id"].as_str().or_else(|| watcher["job_id"].as_str());
        direct_download::compact_provider_completion(&args, &mut download);
        json!({"operation":"download","schema_version":1,"state":state,
            "download_job_id":download_id,"job_id":watcher_id.unwrap_or(&download_id),
            "watch_job_id":watcher_id,"download":download,"watcher":watcher})
    }

    async fn finish_torrentio_discovery(
        &self,
        data: Value,
        filters: Option<crate::torrentio::TorrentioFilters>,
        limit: usize,
        cancel: CancellationToken,
        profile: Option<&Path>,
        verify_cache: bool,
    ) -> Value {
        if data["state"] != "completed" {
            return data;
        }
        let mut registration = if let Some(filters) = filters {
            let signal = cancel.clone();
            match tokio::task::spawn_blocking(move || crate::torrentio::filter_candidates(data, filters, limit, signal)).await {
                Ok(Ok(value)) => value,
                _ if cancel.is_cancelled() => return json!({"state":"cancelled"}),
                _ => return failure("filtering_failed", "Torrentio metadata could not be filtered; no stream was resolved"),
            }
        } else {
            let mut data = data;
            let mut streams = data["streams"].take();
            let limited = if data.get("indexers").is_some() {
                let rows = streams.as_array_mut().expect("combined discovery yields an array");
                let capped = rows.len() > limit;
                rows.truncate(limit);
                json!(capped)
            } else {
                data["limited"].clone()
            };
            let mut registration = json!({"streams":streams, "metadata":{
                "media_type":data["media_type"],"id":data["id"],"total":data["total"],
                "skipped":data["skipped"],"limited":limited
            }});
            torrentio_discovery::combined_metadata(&data, &mut registration["metadata"]);
            registration
        };
        if verify_cache {
            crate::torbox_cache::annotate_streams(&mut registration, profile, cancel.clone()).await;
        }
        Box::pin(torrentio_registry::register(registration, cancel, profile.map(Path::to_path_buf))).await
    }

    async fn inspect(&self, arguments: Value, ffprobe: &Path, cancel: CancellationToken, stream_profile:Option<&Path>) -> Value {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Request {
            #[serde(default)]
            stream_id: Option<String>,
            #[serde(default)]
            provider_file: Option<Value>,
            #[serde(default)]
            allow_provider_download: bool,
            #[serde(default)]
            limits: MediaInspectionLimits,
            #[serde(default)]
            selection: StreamSelection,
        }
        let request = match serde_json::from_value::<Request>(arguments) {
            Ok(value) => value,
            Err(_) => {
                return failure(
                    "invalid_request",
                    "Supply exactly one stream_id or provider_file, optional limits and selection",
                );
            }
        };
        if request.stream_id.is_some() == request.provider_file.is_some()
            || request.provider_file.as_ref().is_some_and(|v| !v.is_object())
        {
            return failure("invalid_request", "Supply exactly one stream_id or provider_file");
        }
        let started = Instant::now();
        // Validate inspection limits before any provider side effect.
        if let Err(error) = validate_inspection_parameters(&request.limits, &request.selection) {
            return failure("invalid_request", &error.to_string());
        }
        let provider_file = request.provider_file.is_some();
        let resolved = if let Some(file) = request.provider_file {
            Box::pin(provider_files::resolve(file, cancel.clone(), stream_profile)).await
        } else {
            Box::pin(torrentio_registry::resolve(
                request.stream_id.as_deref().unwrap_or_default(),request.allow_provider_download,
                cancel.clone(),45,stream_profile)).await
        };
        finish_inspection(resolved, provider_file, request.limits, request.selection, ffprobe, cancel, started).await
    }

    async fn compare_stream_subtitles(
        &self,
        mut arguments: Value,
        ffprobe: &Path,
        cancel: CancellationToken,
        stream_profile:Option<&Path>,
    ) -> Value {
        let started = Instant::now();
        let object = arguments.as_object_mut().unwrap();
        let stream_id = object.remove("stream_id");
        let provider_file = object.remove("provider_file");
        let allowed = object
            .remove("allow_provider_download")
            .unwrap_or(json!(false));
        if stream_id.is_some() == provider_file.is_some()
            || stream_id.as_ref().is_some_and(|id| id.as_str().is_none_or(|s| {
                s.len() != 32 || !s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
            }))
            || !allowed.is_boolean()
            || (provider_file.is_some() && allowed == true)
            || object.contains_key("source")
        {
            return failure(
                "invalid_request",
                "Supply one stream_id or provider_file, one track selector and local candidates; allow_provider_download applies only to Torrentio",
            );
        }
        if let Some(file) = &provider_file
            && let Err(message) = provider_files::validate_resolution(file)
        {
            return failure("invalid_request", message);
        }
        object.insert(
            "source".into(),
            json!({"kind":"media","input":{"kind":"local_file","path":"validation"}}),
        );
        let mut request: crate::media::subtitles::SubtitleComparisonRequest =
            match serde_json::from_value(arguments) {
                Ok(request) => request,
                Err(_) => return failure("invalid_request", "Invalid subtitle comparison fields"),
            };
        if let Err(error) = request.validate() {
            return failure("invalid_request", &error.to_string());
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(request.limits.timeout_seconds);
        let parsed = tokio::select! {
            biased;
            _ = cancel.cancelled() => return json!({"state":"cancelled"}),
            result = tokio::time::timeout_at(deadline, crate::media::subtitles::parse_candidates(&request)) => match result {
                Ok(Ok(candidates)) => candidates,
                Ok(Err(_)) => return failure("subtitle_comparison_failed", "Could not read local subtitle candidates"),
                Err(_) => return json!({"state":"partial","reason":"candidate_read_timeout"}),
            }
        };
        if let Some(result) = parsed.unreadable_result() {
            return result;
        }
        let permission = allowed.as_bool().expect("validated permission");
        let existing_file = provider_file.is_some();
        let resolve = async {
            if let Some(file) = provider_file {
                Box::pin(provider_files::resolve(file, cancel.clone(), stream_profile)).await
            } else {
                let token = stream_id.as_ref().and_then(Value::as_str).expect("validated stream ID");
                Box::pin(torrentio_registry::resolve(
                    token, permission, cancel.clone(), request.limits.timeout_seconds, stream_profile)).await
            }
        };
        let Ok(mut resolved) = tokio::time::timeout_at(deadline, resolve).await else {
            return json!({"state":"executor_timeout","side_effects_unknown":permission});
        };
        if let Some(fields) = resolved.as_object_mut() {
            fields.remove("_info_hash_v1");
        }
        let url = resolved
            .as_object_mut()
            .and_then(|o| o.remove("url"))
            .and_then(|v| v.as_str().map(str::to_owned));
        if resolved["state"] != "ready" {
            return resolved;
        }
        let Some(url) = url else {
            return failure(
                "missing_stream_url",
                "Provider returned no direct media URL",
            );
        };
        if tokio::time::Instant::now() >= deadline {
            return json!({"state":"partial","reason":"reference_timeout","stream":resolved["stream"]});
        }
        request.source = crate::media::subtitles::SubtitleSource::Media {
            input: MediaInput::RemoteHttps {
                url,
                size_bytes: if existing_file { resolved["stream"]["size_bytes"].as_u64() } else { None },
            },
        };
        match crate::media::subtitles::compare_parsed(
            request,
            parsed,
            ffprobe,
            &crate::torrent::TorrentRuntime::bundled(),
            None,
            cancel,
            deadline,
        )
        .await
        {
            Ok(mut value) => {
                value["operation"] = json!("compare_stream_subtitles");
                value["stream"] = resolved["stream"].clone();
                if existing_file {
                    value["cloud_download_started"] = json!(false);
                }
                value["elapsed_ms"] = json!(started.elapsed().as_millis());
                value
            }
            Err(_) => failure(
                "subtitle_comparison_failed",
                "Invalid or unavailable stream source; no subtitle compatibility verified",
            ),
        }
    }
}

async fn finish_inspection(
    mut resolved: Value, provider_file: bool, limits: MediaInspectionLimits, selection: StreamSelection,
    ffprobe: &Path, cancel: CancellationToken, started: Instant,
) -> Value {
    // Remove the private URL before creating any tool output, including failures.
    let info_hash = resolved.as_object_mut().and_then(|object| object.remove("_info_hash_v1"));
    let url = resolved
        .as_object_mut()
        .and_then(|o| o.remove("url"))
        .and_then(|v| v.as_str().map(str::to_owned));
    if resolved["state"] != "ready" {
        return resolved;
    }
    let Some(url) = url else {
        return failure(
            "missing_stream_url",
            "Provider returned no direct media URL",
        );
    };
    let cache = provider_file
        .then(|| {
            InspectionCache::provider(
                info_hash.as_ref()?.as_str()?,
                &resolved["stream"],
                ffprobe,
            )
        })
        .flatten();
    let input = MediaInspectionRequest {
        input: MediaInput::RemoteHttps {
            url,
            size_bytes: if provider_file { resolved["stream"]["size_bytes"].as_u64() } else { None },
        },
        limits,
        selection,
    };
    let cached = match &cache {
        Some(cache) if !cancel.is_cancelled() && input.validate().is_ok() => {
            cache.lookup(&input.limits, &input.selection).await
        }
        _ => None,
    };
    let mut outcome = match cached {
        Some(report) if !cancel.is_cancelled() => Ok(crate::media::InspectionOutcome {
            report: Some(report),
            failure_code: None,
            diagnostic: None,
        }),
        _ => inspect_media(input, ffprobe, cancel.clone()).await,
    };
    if let Ok(outcome) = &mut outcome
        && outcome.failure_code.is_none()
        && let Some(media) = &mut outcome.report
        && let Some(name) = resolved["stream"]["filename"].as_str()
        && let Some(name) = Path::new(name).file_name().and_then(|name| name.to_str())
    {
        media.check_filename(name);
    }
    if let (Some(cache), Ok(outcome)) = (&cache, &outcome)
        && !cancel.is_cancelled()
    {
        cache.save(outcome).await;
    }
    match outcome {
        Ok(outcome) => json!({"schema_version":1,"operation":"inspect_stream",
            "state": if outcome.report.is_none() {"failed"} else if outcome.failure_code.is_some() {"partial"} else {"completed"},
            "stream":resolved["stream"], "media":outcome.report,
            "failure_code":outcome.failure_code, "diagnostic":outcome.diagnostic,
            "elapsed_ms":started.elapsed().as_millis(), "identity_evidence":if provider_file {"provider_manifest_not_content_hash"} else {"torrentio_reference_not_content_hash"}}),
        Err(SearchError::InvalidRequest(message)) => failure("invalid_media_source", &message),
        Err(_) => failure(
            "inspection_failed",
            "Media source or ffprobe failed; no verified stream result",
        ),
    }

}

pub fn tools() -> Vec<Value> {
    let mut reference = json!({"type":"object","properties":{"kind":{"type":"string","enum":["magnet","https","provider_transfer","torrentio_stream"]},"uri":{"type":"string"},"id":{"type":"string"},"service":{"type":"string","enum":["realdebrid","alldebrid","offcloud","torbox","premiumize","debridlink","easydebrid"],"description":"Provider owning a provider_transfer ID; defaults to realdebrid only for legacy requests"}},"required":["kind"],"additionalProperties":false});
    if cfg!(windows) {
        let properties = reference["properties"].as_object_mut().expect("reference properties");
        properties["kind"]["enum"].as_array_mut().expect("reference kinds").push(json!("torrent_file"));
        properties.insert("torrent".into(), json!({"type":"object","description":"Original resolved torrent reference from listing or inspection"}));
        properties.insert("info_hash_v1".into(), json!({"type":"string","pattern":"^[0-9a-f]{40}$"}));
        properties.insert("file_id".into(), json!({"type":"integer","minimum":0,"maximum":9999}));
    }
    let mut definitions = vec![
        (
            "provider_files",
            "Read files of one EXISTING cloud transfer without adding a magnet, selecting cloud files, generating links or downloading. Supply service and transfer_id; TorBox also accepts exact info_hash_v1 for account lookup. Optional episode_filter lists matching video and subtitle filenames and counts uncertain videos. Original string file IDs are retained for agent selection. Use inspect_stream.provider_file for bounded inspection of one ready file.",
            json!({"service":{"type":"string","enum":["realdebrid","alldebrid","offcloud","torbox","premiumize","debridlink","easydebrid"]},"transfer_id":{"type":"string","pattern":"^[A-Za-z0-9_-]{1,128}$"},"info_hash_v1":{"type":"string","pattern":"^[a-fA-F0-9]{40}$","description":"Exact torrent hash; existing TorBox library only, never starts a cloud transfer"},"episode_filter":crate::torrent::coverage::EpisodeFileFilter::schema()}),
            vec!["service"],
        ),
        (
            "monitor_manage",
            "Add, update, pause or resume an exact tracked title and season. Record a local download with its watcher, or a completed remote download by its job ID. Refresh confirms watcher progress. No search or download is run.",
            json!({"action":{"enum":["add","update","pause","resume","record","refresh"]},"title":{"type":"string","minLength":1,"maxLength":200},"season":{"type":"integer","minimum":0,"maximum":65535},"current_episode":{"type":"integer","minimum":0,"maximum":65535},"quality":{"type":"string"},"source_type":{"enum":["debrid","public","private","private_tracker"]},"tracker_name":{"type":"string"},"episodes_per_drop":{"type":"integer","minimum":1,"maximum":50},"air_day":{"type":"string"},"release_window":{"type":"string"},"episode":{"type":"integer","minimum":0,"maximum":65535},"download_job_id":{"type":"string","pattern":"^[a-f0-9]{32}$"},"watch_job_id":{"type":"string","pattern":"^[a-f0-9]{32}$"},"replace_failed":{"type":"boolean"}}),
            vec!["action","title","season"],
        ),
        (
            "storage",
            "Plan or reserve disk space for files YOU already chose. Considers shared cross-process reservations on each volume; insufficient space is explicit. action=plan has no reservation, reserve returns reservation_id, release takes that ID. No search or download. Reservations require explicit release; use temporary_bytes for extra mux space.",
            json!({"action":{"type":"string","enum":["plan","reserve","release"],"default":"plan"},"directories":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":32,"description":"Existing absolute candidate directories; omitted scans fixed drives on Windows"},"relative_directory":{"type":"string","default":"Movies","description":"Agent-selected folder policy, e.g. Series/Title/Season 02"},"size_bytes":{"type":"integer","minimum":1},"temporary_bytes":{"type":"integer","minimum":0},"reservation_id":{"type":"string","pattern":"^[a-f0-9]{32}$"}}),
            vec![],
        ),
        (
            "subtitle_deduplicate",
            "Compare dialogue in 1..32 chosen LOCAL subtitles and return duplicate groups, ignoring timestamps and serialization styling. Preserves original files and all candidates, never chooses a translator, deletes text, rewrites Arabic or claims synchronization. Agent decides which to use.",
            json!({"paths":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":32}}),
            vec!["paths"],
        ),
        (
            "media_mux",
            "Losslessly copy a chosen local video's streams plus explicitly selected subtitle files into a NEW MKV. Verify stream count, codecs and new subtitle language tags before exclusive publication. Original media/subtitles and existing outputs are never replaced/deleted. Optional cross-volume scratch; insufficient space can explicitly save ALL selected sidecars instead. Requires ffmpeg/ffprobe; mux verification does not prove synchronization or full file integrity.",
            json!({"video_path":{"type":"string"},"output_path":{"type":"string"},"subtitles":{"type":"array","minItems":1,"maxItems":8,"items":{"type":"object","properties":{"path":{"type":"string"},"language":{"type":"string","pattern":"^[a-z]{2,3}$"},"title":{"type":"string"}},"required":["path","language"],"additionalProperties":false}},"working_directories":{"type":"array","items":{"type":"string"},"maxItems":32},"timeout_seconds":{"type":"integer","minimum":1,"maximum":1800,"default":300},"on_insufficient_space":{"type":"string","enum":["fail","sidecar"],"default":"fail"}}),
            vec!["video_path", "output_path", "subtitles"],
        ),
        (
            "download_watch",
            "Explicitly schedule a detached bounded watcher for ONE acknowledged aria2 download, binding target_path to its recorded submission. Waits for exact selected size, stable file and absent .aria2 marker, optionally checks SHA256. Only explicit embedded_reference, sync_jobs and mux_request run afterward. Sync jobs may use the one extracted reference. Ambiguous track selection stops before sync. No search, playback or new download. Outputs and originals preserved. Set wait_ms up to 20000 to return the latest durable watcher receipt from this call. Use execution_status with the returned job ID for longer jobs. Unverified sync blocks requested mux unless allow_unverified_mux=true. Duplicate starts reuse the existing watcher.",
            json!({"wait_ms":{"type":"integer","minimum":0,"maximum":status::MAX_WAIT_MS},"download_job_id":{"type":"string","pattern":"^[a-f0-9]{32}$"},"target_path":{"type":"string"},"expected_size_bytes":{"type":"integer","minimum":1},"expected_sha256":{"type":"string","pattern":"^[a-fA-F0-9]{64}$"},"timeout_seconds":{"type":"integer","minimum":1,"maximum":86400,"default":3600},"embedded_reference":{"type":"object","properties":{"stream_index":{"type":"integer","minimum":0,"maximum":10000},"tagged_language":{"type":"string","pattern":"^[A-Za-z]{2,3}$","description":"A canonical language or an equivalent tag, e.g. en/eng or ar/ara"},"output_path":{"type":"string"}},"required":["output_path"],"oneOf":[{"required":["stream_index"]},{"required":["tagged_language"]}],"additionalProperties":false},"sync_jobs":{"type":"array","maxItems":8,"items":{"type":"object","properties":{"subtitle_path":{"type":"string"},"output_path":{"type":"string"},"reference_subtitle_path":{"type":"string"},"reference_stream":{"type":"string"},"tool":{"type":"string","enum":["auto","alass","lapse","ffsubsync","autosubsync"]}},"required":["subtitle_path","output_path"],"additionalProperties":false}},"mux_request":{"type":"object","properties":{"output_path":{"type":"string"},"subtitles":{"type":"array","minItems":1,"maxItems":8,"items":{"type":"object","properties":{"path":{"type":"string"},"language":{"type":"string"},"title":{"type":"string"}},"required":["path","language"],"additionalProperties":false}},"working_directories":{"type":"array","items":{"type":"string"}},"on_insufficient_space":{"type":"string","enum":["fail","sidecar"]}},"required":["output_path","subtitles"],"additionalProperties":false},"allow_unverified_mux":{"type":"boolean","default":false}}),
            vec!["download_job_id", "target_path", "expected_size_bytes"],
        ),
        (
            "subtitle_repair_encoding",
            "Explicitly undo a reversible UTF-8/Windows-1252 encoding mix-up in one chosen local subtitle. Creates a new copy, preserving original, styling, line endings and cue times. Refuses lossy or ambiguous conversions. No search, download or synchronization.",
            json!({"subtitle_path":{"type":"string"},"output_path":{"type":"string"}}),
            vec!["subtitle_path"],
        ),
        (
            "subtitle_shift",
            "Apply only an explicitly chosen constant offset to a new local subtitle copy, preserving text, styles and encoding. Fast native-timing transformation needs no alass/ffsubsync. Use a supported constant offset from compare_subtitles; never apply it to drift/inconsistent/uncertain results. Does not inspect or search.",
            json!({"subtitle_path":{"type":"string"},"offset_seconds":{"type":"number","minimum":-3600,"maximum":3600},"output_path":{"type":"string"}}),
            vec!["subtitle_path", "offset_seconds"],
        ),
        (
            "download",
            "On Windows, an exact P2P file uses reference.kind=torrent_file, the catalog torrent reference and info_hash_v1, and the chosen file_id. Supply only download.output_dir. Follow the job ID until execution_status returns completed with target_path. Otherwise submit the explicitly chosen file. With local aria2, use on_completion for a requested download verification and subtitle plan. Supply expected_size_bytes, an embedded_reference for the selected dialogue track, and sync_jobs for the chosen external subtitle. The same call can wait up to 20 seconds. With an existing provider transfer use its reference and one exact selection.paths entry. A torrentio_stream reference may enqueue at the provider. A submitted receipt still needs completion evidence.",
            json!({"reference":reference,"selection":{"type":"object","properties":{"paths":{"type":"array","items":{"type":"string"}},"all_media":{"type":"boolean"}},"additionalProperties":false},"download":{"type":"object","properties":{"service":{"type":"string","enum":["auto","none","realdebrid","alldebrid","offcloud","torbox","premiumize","debridlink","easydebrid"]},"client":{"type":"string","enum":["auto","aria2","qbittorrent","idm","fdm"]},"output_dir":{"type":"string"},"remote_host":{"type":"string","description":"Trusted Windows SSH alias, for example pc. Supply an absolute output_dir on that device. TorBox resolution stays local; remote downloader is automatic."},"remote_wait_ms":{"type":"integer","minimum":0,"maximum":20000,"description":"Optional completion wait. Waits on the SSH submission connection or the existing TorBox coordinator if still pending."},"remote_expected_sha256":{"type":"string","pattern":"^[0-9a-fA-F]{64}$","description":"Optional SHA-256 for one selected remote file. Verified before publishing that file."},"remote_subtitle_path":{"type":"string","description":"Optional absolute local path to a prepared subtitle, delivered beside one selected remote file."}},"additionalProperties":false},"filename":{"type":"string"},"allow_provider_download":{"type":"boolean","default":false}}),
            vec!["reference"],
        ),
        (
            "play",
            "Open the exact agent-selected media. Supply one of media (local file or HTTPS URL), Torrentio stream_id, or on Windows provider_file (an existing ready cloud file, resolved directly without Torrentio or starting a provider download). The agent checks and chooses subtitles before play. Pass subtitle_path or subtitle_paths (up to 8), and set default_subtitle_path to the chosen file in that list. The first supplied subtitle is the default if omitted. MPV selects the exact external filename after loading; MPC-HC requests and confirms selection through its own process API; VLC/PotPlayer use explicit subtitle arguments. Returns launch acknowledgement, not proof of playback. No search, ranking, subtitle discovery, synchronization, downloader, installation or global preference changes.",
            json!({"media":{"type":"string"},"stream_id":{"type":"string"},"player":{"type":"string","enum":["auto","mpc","mpv","potplayer","vlc"]},"subtitle_path":{"type":"string"},"subtitle_paths":{"type":"array","maxItems":8,"items":{"type":"string"}},"default_subtitle_path":{"type":"string","description":"Exact path from supplied subtitles to activate by default; first supplied subtitle if omitted. Agent chooses it from the user's request, never by inferred language."},"title":{"type":"string","minLength":1,"maxLength":200},"allow_provider_download":{"type":"boolean","default":false}}),
            vec![],
        ),
        (
            "subtitle_search",
            "Find external subtitles using work/episode identity and optional stream_id, local video_path, or video_identity (choose one). Uses filename, exact size and OpenSubtitles hash when available, without resolving a Torrentio stream. Use view: compact for one copy of each selected-language candidate in subtitles and per-provider status. Match evidence does not guarantee synchronization. No download or timing adjustment.",
            json!({"view":{"type":"string","enum":["compact","full"]},"query":{"type":"string"},"imdb_id":{"type":"string"},"language":{"type":"string","default":"ar"},"release_type":{"type":"string"},"season":{"type":"integer","minimum":0},"episode":{"type":"integer","minimum":1},"stream_id":{"type":"string"},"video_path":{"type":"string"},"video_identity":{"type":"object","properties":{"filename":{"type":"string"},"size_bytes":{"type":"integer","minimum":1},"opensubtitles_hash":{"type":"string","pattern":"^[a-fA-F0-9]{16}$"},"evidence_source":{"type":"string"}},"additionalProperties":false},"providers":{"type":"array","items":{"type":"string","enum":["subdl","subsource","subscene","stremio_opensubtitles"]},"minItems":1}}),
            vec!["query"],
        ),
        (
            "subtitle_download",
            "Download one selected external subtitle, preserving bytes/format and refusing overwrite. Warns about reversible mojibake; any encoding repair is a separate explicit action. A multi-file ZIP returns needs_selection; call again with an exact archive_member. No playback or synchronization. Torrent sidecars use torrent_subtitle_download.",
            json!({"subtitle":{"type":"object"},"output_dir":{"type":"string"},"basename":{"type":"string"},"archive_member":{"type":"string"}}),
            vec!["subtitle", "output_dir"],
        ),
        (
            "subtitle_sync",
            "Adjust one chosen local subtitle against one local video or known-synchronized subtitle reference. With a full local subtitle reference, auto can finish uniform FPS correction or one well-supported offset jump only when every parsed start and end agrees within 2 ms after serialization. Reports torrentx_verified_affine or torrentx_verified_two_segment with timing evidence. Otherwise uses configured LAPSE first and alass on failure or uncertainty, within ONE shared deadline. A solid LAPSE verdict is engine evidence, never independent verification. ffsubsync/autosubsync remain explicit choices; reference_stream selects ffsubsync. Explicit engine choices are respected. Validates cue/text preservation; timing agreement does not prove reference completeness, text quality or whole-work synchronization. Missing reference never becomes verified. Original and existing outputs preserved. Engines are optional, never auto-installed. No search/download/playback.",
            json!({"video_path":{"type":"string"},"reference_subtitle_path":{"type":"string"},"reference_stream":{"type":"string","pattern":"^[as]:[0-9]{1,4}$","description":"ffsubsync only: a:0 is first audio or s:0 first subtitle, zero-based within kind, not global ffprobe index"},"subtitle_path":{"type":"string"},"output_path":{"type":"string"},"tool":{"type":"string","enum":["auto","alass","lapse","ffsubsync","autosubsync"],"default":"auto"},"timeout_seconds":{"type":"integer","minimum":1,"maximum":540,"default":540}}),
            vec!["subtitle_path"],
        ),
        (
            "execution_status",
            "Read an execution job result. Optional wait_ms waits for local receipts or for a remote worker in one SSH connection. Use view:full to recover a full remote manifest. Provider refreshes are single checks. Remote TorBox jobs continue on their own after cloud readiness. Desktop-client completion is not monitored.",
            json!({"job_id":{"type":"string","pattern":"^[a-f0-9]{32}$"},"wait_ms":{"type":"integer","minimum":0,"maximum":status::MAX_WAIT_MS},"view":{"type":"string","enum":["compact","full"],"default":"compact"}}),
            vec!["job_id"],
        ),
        (
            "torrentio_streams",
            "List releases for an exact IMDb/Kitsu identity. Set indexers to [torrentio,torrentsdb] for a combined list with source provenance and cache claims per exact file. Torrentio uses its local manifest; TorrentsDB uses its public P2P catalog. Optionally verify TorBox cache directly by torrent hash. Choose the exact release yourself. No stream resolution, provider additions, or downloads.",
            json!({"media_type":{"type":"string","enum":["movie","series","anime"]},"id":{"type":"string","description":"tt123 for a movie; tt123:season:episode for a series; kitsu:123[:episode] for anime"},"limit":{"type":"integer","minimum":1,"maximum":200,"default":30},"providers":{"type":"array","items":{"type":"string"},"description":"Optional Torrentio source IDs; narrows the sources enabled in your local manifest"},"indexers":{"type":"array","minItems":1,"maxItems":2,"uniqueItems":true,"items":{"enum":["torrentio","torrentsdb"]},"default":["torrentio"]},"verify_torbox_cache":{"type":"boolean","default":false,"description":"Direct read-only lookup of up to 80 distinct returned torrent hashes using the local TorBox configuration. Separate from addon cache claims and cached_only."},"filters":crate::torrentio::filter_schema()}),
            vec!["media_type", "id"],
        ),
        (
            "inspect_stream",
            "Inspect exactly one Torrentio stream_id OR provider_file selected from provider_files using bounded HTTPS ranges and ffprobe. provider_file={service,transfer_id,file_id} reads an existing ready cloud file directly, without Torrentio, magnet addition or changing cloud selection. Torrentio resolution requires allow_provider_download=true because cached claims can enqueue. Reports real tracks and bitrate limits; provider manifests do not prove content hashes or Remux provenance. Never plays or starts a local full download.",
            json!({"stream_id":{"type":"string","pattern":"^[a-f0-9]{32}$"},"allow_provider_download":{"type":"boolean","default":false},"limits":{"type":"object","properties":{"timeout_seconds":{"type":"integer","minimum":1,"maximum":120,"default":60},"max_read_bytes":{"type":"integer","minimum":65536,"maximum":134217728,"default":16777216}},"additionalProperties":false},"selection":{"type":"object","properties":{"video_stream_index":{"type":"integer"},"audio_languages":{"type":"array","items":{"type":"string"}},"subtitle_languages":{"type":"array","items":{"type":"string"}}},"additionalProperties":false}}),
            vec![],
        ),
        (
            "compare_stream_subtitles",
            "Compare local subtitle candidates with bounded samples from one exact provider_file or Torrentio stream_id. Use provider_file for an existing ready cloud file. Only Torrentio requires allow_provider_download=true. Default 12 seconds/8 MiB includes resolution. No full media read, audio fallback or file changes.",
            {
                let schema = crate::media::subtitles::schema();
                let mut fields = schema["properties"].as_object().unwrap().clone();
                fields.remove("source");
                fields.insert(
                    "stream_id".into(),
                    json!({"type":"string","pattern":"^[a-f0-9]{32}$"}),
                );
                fields.insert(
                    "allow_provider_download".into(),
                    json!({"type":"boolean","default":false}),
                );
                Value::Object(fields)
            },
            vec!["candidates"],
        ),
    ];
    definitions.push((
        "play_on_tv",
        "List paired TVs, queue one explicitly requested playback session or read its state. Pass the exact selected ready media and chosen subtitles. Use wait_ms up to 20000 on play/status for a device playback receipt. Report playback as started only with playback_confirmed=true. Reuse the session_id if still waiting; never submit again just to check.",
        json!({
            "action":{"type":"string","enum":["play","status","list_devices"]},
            "device_id":{"type":"string","description":"Exact device ID from list_devices"},
            "session_id":{"type":"string","description":"Exact session ID from play"},
            "title":{"type":"string","maxLength":200},
            "provider_file":{"type":"object","properties":{
                "service":{"type":"string","enum":["realdebrid","alldebrid","offcloud","torbox","premiumize","debridlink","easydebrid"]},
                "transfer_id":{"type":"string"},"file_id":{"type":"string"}},
                "required":["service","transfer_id","file_id"],"additionalProperties":false},
            "stream_id":{"type":"string","description":"Exact Torrentio stream ID"},
            "direct_url":{"type":"string","description":"Ready HTTPS media link, reachable from the television"},
            "start_ms":{"type":"integer","minimum":0},
            "wait_ms":{"type":"integer","minimum":0,"maximum":20000,"description":"Wait for the TV to confirm playback or report failure; valid for play or status."},
            "subtitles":{"type":"array","maxItems":4,"items":{
                "type":"object","properties":{"id":{"type":"string"},"language":{"type":"string"},
                "format":{"type":"string","enum":["srt","vtt","ass"]},"default":{"type":"boolean"},
                "url":{"type":"string"},"path":{"type":"string","description":"Explicit local UTF-8 subtitle to send to the relay"}},
                "required":["id","language","format"],"additionalProperties":false}}
        }),
        vec!["action"],
    ));
    let mut completion_properties = definitions.iter()
        .find(|definition| definition.0 == "download_watch")
        .and_then(|definition| definition.2.as_object())
        .expect("watcher definition").clone();
    completion_properties.remove("download_job_id");
    completion_properties.remove("target_path");
    let completion = json!({"type":"object","properties":completion_properties,
        "required":["expected_size_bytes"],"additionalProperties":false});
    definitions.drain(..).map(|(name, description, properties, required)| {
        let mut definition = json!({
        "name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false},
        "annotations":{"readOnlyHint":matches!(name,"provider_files"|"execution_status"|"subtitle_search"|"torrentio_streams"|"subtitle_deduplicate"),"destructiveHint":false,"openWorldHint":!matches!(name,"storage"|"subtitle_deduplicate"|"media_mux"|"download_watch"|"subtitle_shift"|"subtitle_repair_encoding"|"subtitle_sync")},
        "outputSchema":{"type":"object","properties":{"state":{"type":"string"}},"required":["state"],"additionalProperties":true}
        });
        if matches!(name, "inspect_stream" | "compare_stream_subtitles") {
            definition["inputSchema"]["properties"]["provider_file"] = provider_files::file_selector_schema();
            definition["inputSchema"]["oneOf"] = json!([{"required":["stream_id"]},{"required":["provider_file"]}]);
            if name == "compare_stream_subtitles" {
                definition["inputSchema"]["allOf"] = json!([{"oneOf":[
                    {"required":["stream_index"]},{"required":["tagged_language"]}
                ]}]);
            }
        } else if name == "play" && cfg!(windows) {
            definition["inputSchema"]["properties"]["provider_file"] = provider_files::file_selector_schema();
            definition["inputSchema"]["properties"]["network_buffer"] = json!({
                "type":"boolean","default":true,"description":"Apply per-launch memory buffering and reconnect options to MPV/mpv.net for HTTPS. Set false to use the player's own network settings."});
            definition["inputSchema"]["oneOf"] = json!([
                {"required":["media"]},{"required":["stream_id"]},{"required":["provider_file"]}
            ]);
        } else if name == "provider_files" {
            definition["inputSchema"]["oneOf"] = json!([{"required":["transfer_id"]},{"required":["info_hash_v1"]}]);
        } else if name == "download" && cfg!(windows) {
            definition["inputSchema"]["properties"]["on_completion"] = completion.clone();
        } else if name == "subtitle_sync" {
            definition["inputSchema"]["properties"]["reference_pgs_stream_index"] = json!({
                "type":"integer","minimum":0,"maximum":65535,
                "description":"Exact global PGS subtitle index from a local video's inspection. Requires video_path. Mutually exclusive with reference_stream. Uses visibility timing only."
            });
        }
        definition
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[tokio::test]
    async fn download_watcher_preflight_rejects_invalid_plan_before_submission() {
        let root = tempfile::tempdir().unwrap();
        let bridge = ExecutionBridge {
            skill_directory: root.path().into(),
            python: root.path().join("missing-python.exe"),
        };
        let baseline = json!({
            "reference":{"kind":"https","uri":"https://example.invalid/fixture.mkv"},
            "filename":"fixture.mkv",
            "download":{"client":"aria2","service":"none","output_dir":root.path()},
            "on_completion":{"expected_size_bytes":10}
        });
        for (key, value) in [
            ("wait_ms", json!(20001)),
            ("download_job_id", json!("f".repeat(32))),
            ("expected_size_bytes", json!(0)),
        ] {
            let mut args = baseline.clone();
            args["on_completion"][key] = value;
            let rejected = bridge.call_with_stream_profile(
                "download", args, Path::new("ffprobe.exe"),
                CancellationToken::new(), Some(root.path()),
            ).await;
            assert_eq!(rejected["error"]["code"], "invalid_request");
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    fn fixture(name: &str, script: &str) -> (tempfile::TempDir, ExecutionBridge) {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join(name), script).unwrap();
        let bridge = ExecutionBridge {
            python: std::env::var_os("TORRENT_SEARCH_TEST_PYTHON")
                .map(PathBuf::from)
                .unwrap_or_else(|| "python".into()),
            skill_directory: directory.path().into(),
        };
        (directory, bridge)
    }

    #[tokio::test]
    async fn bootstrap_loads_sibling_modules_and_preserves_one_operation() {
        let (directory, bridge) = fixture(
            "ai_assistant.py",
            "import json,sys\nfrom sibling import value\nr=json.load(sys.stdin)\nprint(json.dumps({'state':'completed','operation':r['operation'],'value':value}))\n",
        );
        std::fs::write(directory.path().join("sibling.py"), "value = 42\n").unwrap();
        let result = bridge
            .run_legacy_executor(
                "ai_assistant.py",
                json!({"schema_version":1,"operation":"status","job_id":"a".repeat(32)}),
                CancellationToken::new(),
                10,
            )
            .await;
        assert_eq!(
            result,
            json!({"state":"completed","operation":"status","value":42})
        );
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn compatibility_executor_receives_remote_and_monitor_requests() {
        let (directory, bridge) = fixture(
            "ai_assistant.py",
            "import json,os,sys\nr=json.load(sys.stdin)\nprint(json.dumps({'state':'completed','request':r,'profile':os.environ['TORRENTX_CONFIG_DIR']}))\n",
        );
        let profile = directory.path().join("profile");
        let job = "a".repeat(32);
        let record = profile.join("torrentx-execution").join(format!("{job}.json"));
        local_job::write_record(
            &record,
            &json!({"operation":"download","result":{"state":"submitted","remote_host":"media-host"}}),
        ).unwrap();
        for (tool, operation, mut request) in [
            ("download", "download", json!({"download":{"remote_host":"media-host"}})),
            ("execution_status", "status", json!({"job_id":job})),
            ("monitor_manage", "monitor_manage", json!({"action":"pause","title":"Example","season":1})),
        ] {
            let result = bridge.call_with_stream_profile(
                tool, request.clone(), Path::new("unused"), CancellationToken::new(), Some(&profile),
            ).await;
            request["schema_version"] = json!(1);
            request["operation"] = json!(operation);
            assert_eq!(result["request"], request);
            assert_eq!(Path::new(result["profile"].as_str().unwrap()), profile);
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn compatibility_download_can_wait_for_the_same_pending_provider_job() {
        let script = r#"
import json, os, sys
from pathlib import Path
request = json.load(sys.stdin)
assert request["operation"] == "download"
profile = Path(os.environ["TORRENTX_CONFIG_DIR"])
job_id = "a" * 32
pending = {"state":"waiting_provider","remote_auto_wait":True,"job_id":job_id,
           "transfer_id":"42","remote_host":"media-host","completion_confirmed":False}
jobs = profile / "torrentx-execution"
jobs.mkdir(parents=True)
record = jobs / (job_id + ".json")
record.write_text(json.dumps({"operation":"download","result":pending}))
print(json.dumps(pending))
"#;
        let mut measured = Vec::new();
        for wait_ms in [0, 3000] {
            let (directory, bridge) = fixture("ai_assistant.py", script);
            let profile = directory.path().join("profile");
            let job_id = "a".repeat(32);
            let record = profile.join("torrentx-execution").join(format!("{job_id}.json"));
            let writing = record.clone();
            let writer = tokio::spawn(async move {
                tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    while !writing.exists() {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                }).await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(350)).await;
                local_job::write_record(&writing, &json!({"operation":"download","result":{
                    "job_id":"a".repeat(32),"transfer_id":"42","remote_host":"media-host",
                    "state":"completed","remote_auto_wait":false,"completion_confirmed":true,
                    "subtitle":{"state":"completed","integrity_verified":true}
                }})).unwrap();
            });
            let start = tokio::time::Instant::now();
            let first = bridge.call_with_stream_profile(
                "download", json!({"download":{"remote_host":"media-host","remote_wait_ms":wait_ms}}),
                Path::new("unused"), CancellationToken::new(), Some(&profile),
            ).await;
            assert_eq!(first["job_id"], job_id);
            let final_receipt = if wait_ms == 0 {
                assert_eq!(first["state"], "waiting_provider");
                bridge.call_with_stream_profile(
                    "execution_status", json!({"job_id":job_id,"wait_ms":3000}),
                    Path::new("unused"), CancellationToken::new(), Some(&profile),
                ).await
            } else {
                assert_eq!(first["operation"], "download");
                first
            };
            measured.push(start.elapsed().as_millis());
            writer.await.unwrap();
            assert_eq!(final_receipt["state"], "completed");
            assert_eq!(final_receipt["transfer_id"], "42");
            assert_eq!(final_receipt["completion_confirmed"], true);
            assert_eq!(final_receipt["subtitle"]["integrity_verified"], true);
        }
        println!("remote_provider_two_calls_ms={} single_call_ms={}", measured[0], measured[1]);
    }

    #[tokio::test]
    async fn unknown_status_is_reported_with_no_interpreter() {
        let directory = tempfile::tempdir().unwrap();
        let bridge = ExecutionBridge {
            python: directory.path().join("absent-python.exe"),
            skill_directory: directory.path().into(),
        };
        let result = bridge
            .call_with_stream_profile(
                "execution_status",
                json!({"job_id":"a".repeat(32)}),
                Path::new("unused"),
                CancellationToken::new(),
                Some(directory.path()),
            )
            .await;
        assert_eq!(
            result,
            json!({"schema_version":1,"operation":"status","state":"failed",
                   "error":{"code":"ValueError","message":"Unknown job_id"}})
        );
    }

    #[tokio::test]
    async fn subtitle_comparison_validates_before_resolving_and_keeps_urls_private() {
        let (directory, bridge) = fixture("torrentio.py","raise AssertionError('native registry must not use Python')");
        let profile=directory.path().join("profile");
        let record=profile.join("torrentx-streams").join(format!("{}.json", "a".repeat(32)));
        local_job::write_record(&record,&json!({"expires_at":9_999_999_999_u64,
            "url":"https://torrentio.strem.fun/resolve/torbox/private-key/hash/null/1/example.mkv",
            "stream":{"stream_id":"a".repeat(32),"transport":"debrid","cache_status":"claimed_cached"}})).unwrap();
        let candidate = directory.path().join("local.srt");
        std::fs::write(&candidate, "1\n00:00:01,000 --> 00:00:02,000\nText\n").unwrap();
        let valid = json!({"stream_id":"a".repeat(32),"stream_index":1,"candidates":[{"id":"chosen","path":candidate}]});
        let result = bridge
            .call_with_stream_profile(
                "compare_stream_subtitles",
                valid.clone(),
                Path::new("missing"),
                CancellationToken::new(),
                Some(&profile),
            )
            .await;
        assert_eq!(result["state"], "needs_provider_resolution");
        assert!(!result.to_string().contains("private-key"));
        let invalid_subtitle = directory.path().join("empty.srt");
        std::fs::write(&invalid_subtitle, "").unwrap();
        let mut unreadable = valid.clone();
        unreadable["allow_provider_download"] = json!(true);
        unreadable["candidates"] = json!([{"id":"empty","path":invalid_subtitle}]);
        let skipped = bridge.call_with_stream_profile(
            "compare_stream_subtitles", unreadable, Path::new("missing"),
            CancellationToken::new(), Some(directory.path()),
        ).await;
        assert_eq!(skipped["reason"], "no_readable_candidates");
        assert_eq!(skipped["candidates"][0]["id"], "empty");
        let mut mixed = valid.clone();
        mixed["candidates"].as_array_mut().unwrap().push(json!({"id":"empty","path":invalid_subtitle}));
        assert_eq!(bridge.call_with_stream_profile(
            "compare_stream_subtitles", mixed, Path::new("missing"),
            CancellationToken::new(), Some(&profile),
        ).await["state"], "needs_provider_resolution");
        for (key, value) in [
            ("source", json!({})),
            ("allow_provider_download", json!("true")),
            ("stream_index", json!(-1)),
            ("unexpected", json!(true)),
        ] {
            let mut invalid = valid.clone();
            invalid[key] = value;
            let result = bridge
                .call_with_stream_profile(
                    "compare_stream_subtitles",
                    invalid,
                    Path::new("missing"),
                    CancellationToken::new(),
                Some(&profile),
                )
                .await;
            assert_eq!(result["state"], "failed", "{result}");
            assert_eq!(result["error"]["code"], "invalid_request", "{result}");
        }
    }

    #[tokio::test]
    async fn filtered_discovery_registers_only_selected_streams() {
        let (directory, bridge) = fixture("torrentio.py", "raise AssertionError('discovery must not use Python')");
        let config = directory.path().join("profile");
        let raw = |cached: bool, index: u64, size: u64| json!({"name":if cached{"[TB+] Torrentio 4k"}else{"[TB download] Torrentio 4k"},"title":"Film 2160p BluRay REMUX","behaviorHints":{"videoSize":size,"filename":"film.mkv"},"url":format!("https://torrentio.strem.fun/resolve/torbox/private-key/{}/null/{index}/film.mkv","a".repeat(40))});
        let body = json!({"streams":[raw(false,1,90_000_000_000),raw(true,2,10_000_000_000),raw(true,3,25_000_000_000),raw(true,4,30_000_000_000)]});
        let request = json!({"media_type":"movie","id":"tt123","limit":1});
        let cancel = CancellationToken::new();
        let data = torrentio_discovery::Discovery::prepare(&request, &config).unwrap().parse(body, true, &cancel).unwrap();
        let filters = crate::torrentio::TorrentioFilters::parse(json!({"cached_only":true,"services":["torbox"],"formats":["remux"],"release_sources":["bluray"],"size":{"gt":"20GB"}})).unwrap();
        let value = bridge.finish_torrentio_discovery(data, Some(filters), 1, cancel, Some(&config), false).await;
        assert_eq!(value["state"], "completed", "{value}");
        assert_eq!(value["operation"], "torrentio_streams");
        assert_eq!(value["streams"][0]["file_index"], 3);
        assert_eq!(
            value["filter_summary"],
            json!({"input":4,"matched":2,"uncertain":1,"excluded":1,"returned":1})
        );
        assert!(!value.to_string().contains("private-key"));
        assert!(!value.to_string().contains("/resolve/"));
        assert_eq!(
            std::fs::read_dir(config.join("torrentx-streams"))
                .unwrap()
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn provider_file_inspection_redacts_urls_and_waits_without_probing() {
        let result=finish_inspection(
            json!({"state":"waiting_provider","url":"https://private.invalid/token=secret","cloud_download_started":false}),
            true, MediaInspectionLimits::default(), StreamSelection::default(),Path::new("must-not-run"),
            CancellationToken::new(),Instant::now()).await;
        assert_eq!(result["state"],"waiting_provider");
        assert!(!result.to_string().contains("secret"));
        let (_directory, bridge) = fixture("provider_stream.py", "raise AssertionError('should not run')");
        let result=bridge.call("inspect_stream",json!({"stream_id":"a".repeat(32),"provider_file":{"service":"alldebrid"}}),Path::new("must-not-run"),CancellationToken::new()).await;
        assert_eq!(result["error"]["code"],"invalid_request");
    }

    #[tokio::test]
    async fn direct_provider_file_uses_the_same_public_https_reader_boundary() {
        let result=finish_inspection(
            json!({"state":"ready","url":"https://127.0.0.1/private?token=secret","stream":{"size_bytes":100}}),
            true,MediaInspectionLimits::default(),StreamSelection::default(),Path::new("must-not-run"),
            CancellationToken::new(),Instant::now()).await;
        assert_eq!(result["error"]["code"],"invalid_media_source");
        assert!(!result.to_string().contains("secret"));
        assert!(!result.to_string().contains("127.0.0.1"));
    }

    #[test]
    fn provider_file_tools_expose_exclusive_source_schemas() {
        let definitions=tools();
        for name in ["provider_files","inspect_stream","compare_stream_subtitles"] {
            let tool=definitions.iter().find(|tool|tool["name"]==name).unwrap();
            assert_eq!(tool["inputSchema"]["oneOf"].as_array().unwrap().len(),2);
        }
        if cfg!(windows) {
            let play = definitions.iter().find(|tool| tool["name"] == "play").unwrap();
            assert_eq!(play["inputSchema"]["oneOf"].as_array().unwrap().len(), 3);
            assert_eq!(
                play["inputSchema"]["properties"]["provider_file"],
                provider_files::file_selector_schema()
            );
        }
        assert_eq!(definitions.iter().find(|t|t["name"]=="provider_files").unwrap()["annotations"]["readOnlyHint"],true);
    }

    #[tokio::test]
    async fn subtitle_comparison_accepts_one_owned_file_and_uses_the_isolated_profile() {
        let (directory, bridge) = fixture("ai_assistant.py", "raise AssertionError('native provider path')");
        let profile = directory.path().join("isolated-profile");
        std::fs::create_dir(&profile).unwrap();
        std::fs::write(profile.join("debrid.json"), "{}").unwrap();
        let candidate = directory.path().join("chosen.srt");
        std::fs::write(&candidate, "1\n00:00:01,000 --> 00:00:02,000\nText\n").unwrap();
        let exact = json!({"provider_file":{"service":"torbox","transfer_id":"42","file_id":"2"},
                           "stream_index":1,"candidates":[{"id":"chosen","path":candidate}]});
        let call = |args| bridge.call_with_stream_profile(
            "compare_stream_subtitles", args, Path::new("unused"),
            CancellationToken::new(), Some(&profile),
        );
        let missing_key = call(exact.clone()).await;
        assert_eq!(missing_key["error"]["message"], "Provider API key is not configured");
        for (key, value) in [
            ("stream_id", json!("a".repeat(32))),
            ("allow_provider_download", json!(true)),
            ("provider_file", json!({"service":"torbox","transfer_id":"42"})),
            ("provider_file", json!({"service":"torbox","transfer_id":"42","file_id":"2",
                                    "url":"https://example.invalid/private"})),
        ] {
            let mut invalid = exact.clone();
            invalid[key] = value;
            assert_eq!(call(invalid).await["error"]["code"], "invalid_request");
        }
        assert!(!missing_key.to_string().contains("https://"));
    }

    #[tokio::test]
    async fn metadata_failures_and_private_urls_do_not_leak_into_tool_output() {
        let result=finish_inspection(
            json!({"state":"ready","url":"https://127.0.0.1/private?token=secret","stream":{"info_hash_v1":"a".repeat(40)}}),
            false,MediaInspectionLimits::default(),StreamSelection::default(),Path::new("missing"),
            CancellationToken::new(),Instant::now()).await;
        assert_eq!(result["state"], "failed");
        assert_eq!(result["error"]["code"], "invalid_media_source");
        assert!(!result.to_string().contains("token=secret"));
        assert!(!result.to_string().contains("127.0.0.1"));
    }

    #[tokio::test]
    async fn malformed_executor_output_is_redacted() {
        let (_directory, bridge) =
            fixture("ai_assistant.py", "print('secret=private invalid JSON')\n");
        let result = bridge
            .run_legacy_executor("ai_assistant.py", json!({}), CancellationToken::new(), 10)
            .await;
        assert_eq!(result["error"]["code"], "executor_protocol_failed");
        assert!(!result.to_string().contains("secret=private"));
    }

    #[tokio::test]
    async fn timeout_and_cancellation_reap_metadata_processes() {
        for cancelled in [false, true] {
            let (directory, bridge) = fixture(
                "torrentio.py",
                "import os,time\nfrom pathlib import Path\nPath(__file__).with_suffix('.pid').write_text(str(os.getpid()))\ntime.sleep(300)\n",
            );
            let token = CancellationToken::new();
            let signal = token.clone();
            let task_bridge = bridge.clone();
            let task =
                tokio::spawn(
                    async move { task_bridge.run_legacy_executor("torrentio.py", json!({}), token, 1).await },
                );
            if cancelled {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                while !directory.path().join("torrentio.pid").exists() {
                    assert!(tokio::time::Instant::now() < deadline);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                signal.cancel();
            }
            let result = task.await.unwrap();
            assert_eq!(
                result["state"],
                if cancelled {
                    "cancelled"
                } else {
                    "executor_timeout"
                }
            );
            let pid = std::fs::read_to_string(directory.path().join("torrentio.pid")).unwrap();
            // This asks the OS whether that exact PID is still alive, after wait().
            let check = if cfg!(windows) {
                "import ctypes,sys; k=ctypes.windll.kernel32; k.OpenProcess.restype=ctypes.c_void_p; h=k.OpenProcess(0x100000,False,int(sys.argv[1])); sys.exit(0 if not h or k.WaitForSingleObject(ctypes.c_void_p(h),0)==0 else 1)"
            } else {
                "import os,sys\ntry: os.kill(int(sys.argv[1]),0)\nexcept ProcessLookupError: sys.exit(0)\nsys.exit(1)"
            };
            assert!(
                std::process::Command::new(&bridge.python)
                    .args(["-c", check, pid.trim()])
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn stopping_synchronization_reaps_its_engine_descendants() {
        for cancelled in [false, true] {
            let (directory, bridge) = fixture(
                "ai_assistant.py",
                "import json,sys,subprocess,time\nfrom pathlib import Path\njson.load(sys.stdin)\np=subprocess.Popen([sys.executable,'-c','import time;time.sleep(300)'])\nPath(__file__).with_suffix('.childpid').write_text(str(p.pid))\ntime.sleep(300)\n",
            );
            let cancel = CancellationToken::new();
            let signal = cancel.clone();
            let child_bridge = bridge.clone();
            let task = tokio::spawn(async move {
                child_bridge
                    .run_legacy_executor(
                        "ai_assistant.py",
                        json!({"operation":"subtitle_sync"}),
                        cancel,
                        if cancelled { 5 } else { 1 },
                    )
                    .await
            });
            let pid_file = directory.path().join("ai_assistant.childpid");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
            while !pid_file.exists() {
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if cancelled {
                signal.cancel();
            }
            let result = task.await.unwrap();
            assert_eq!(
                result["state"],
                if cancelled {
                    "cancelled"
                } else {
                    "executor_timeout"
                }
            );
            let pid = std::fs::read_to_string(pid_file).unwrap();
            assert!(std::process::Command::new(&bridge.python).args([
                "-c", "import ctypes,sys;k=ctypes.windll.kernel32;k.OpenProcess.restype=ctypes.c_void_p;h=k.OpenProcess(0x100000,False,int(sys.argv[1]));sys.exit(0 if not h or k.WaitForSingleObject(ctypes.c_void_p(h),0)==0 else 1)", pid.trim()
            ]).status().unwrap().success());
        }
    }
}
