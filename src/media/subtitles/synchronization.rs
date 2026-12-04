//! Match and transfer engine timings without rewriting the chosen subtitle.
use super::{
    document::{self, Encoding, TextCue},
    pgs,
    shift::{default_output, output_parent},
    sync_engines::{self, Engine, Installed, Process},
};
use crate::execution::{local_job::{self, Job}, media_tools};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const OPERATION: &str = "subtitle_sync";

struct Request {
    subtitle: PathBuf,
    reference: PathBuf,
    output: PathBuf,
    format: &'static str,
    video: bool,
    stream: Option<String>,
    pgs_index: Option<u32>,
    engines: Vec<Engine>,
    seconds: u64,
}

pub(crate) async fn execute(
    args: Value,
    skill: &Path,
    python: &Path,
    ffprobe: &Path,
    profile: Option<PathBuf>,
    cancel: CancellationToken,
    prior: Duration,
) -> Value {
    let started = Instant::now();
    let mut request = match tokio::task::spawn_blocking(move || Request::parse(&args)).await {
        Ok(Ok(request)) => request,
        Ok(Err(error)) => return local_job::failure(OPERATION, "ValueError", &error),
        Err(_) => {
            return local_job::failure(
                OPERATION,
                "OSError",
                "Could not validate subtitle synchronization paths",
            );
        }
    };
    if cancel.is_cancelled() {
        return json!({"state":"cancelled"});
    }
    let job_profile = profile.clone();
    let job =
        match tokio::task::spawn_blocking(move || Job::start(OPERATION, job_profile.as_deref()))
            .await
        {
            Ok(Ok(job)) => job,
            Ok(Err(error)) => return error,
            Err(_) => {
                return local_job::failure(
                    OPERATION,
                    "OSError",
                    "Could not create the local execution record",
                );
            }
        };
    let deadline = started + Duration::from_secs(request.seconds).saturating_sub(prior);
    let result = match stage_pgs(&mut request, skill, ffprobe, deadline, &cancel).await {
        Ok(staged) => {
            let pgs_index = request.pgs_index;
            let mut result = synchronize(
                Arc::new(request),
                skill,
                python,
                &profile.expect("job requires profile"),
                deadline,
                &cancel,
            ).await;
            if staged.is_some() {
                result["reference_evidence"] = json!("pgs_visibility_timing_only");
                result["reference_kind"] = json!(if pgs_index.is_some() { "embedded_pgs" } else { "sup_file" });
                if let Some(index) = pgs_index {
                    result["reference_pgs_stream_index"] = json!(index);
                }
            }
            result
        }
        Err(result) => result,
    };
    tokio::task::spawn_blocking(move || job.finish(result))
        .await
        .unwrap_or_else(|_| {
            local_job::failure(
                OPERATION,
                "OSError",
                "Could not publish synchronization status",
            )
        })
}

async fn stage_pgs(
    request: &mut Request,
    skill: &Path,
    ffprobe: &Path,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Option<TempDir>, Value> {
    if request.pgs_index.is_none() && (request.video || !pgs::is_sup(&request.reference)) {
        return Ok(None);
    }
    let workspace = tempfile::tempdir()
        .map_err(|_| failure(None, "pgs_staging_failed", "Could not stage the selected PGS reference"))?;
    let input = if let Some(index) = request.pgs_index {
        let Some(probe) = media_tools::locate("ffprobe", Some(ffprobe), skill) else {
            return Err(json!({"state":"needs_dependency","error":{"code":"ffprobe_missing","message":"Install ffprobe to verify the selected PGS track"}}));
        };
        let Some(encoder) = media_tools::locate("ffmpeg", None, skill) else {
            return Err(json!({"state":"needs_dependency","error":{"code":"ffmpeg_missing","message":"Install ffmpeg to extract the selected PGS track"}}));
        };
        let mut args: Vec<OsString> = ["-v","error","-protocol_whitelist","file","-select_streams"]
            .into_iter().map(Into::into).collect();
        args.extend([index.to_string().into(), "-show_entries".into(),
            "stream=index,codec_type,codec_name".into(), "-of".into(), "json".into(),
            request.reference.as_os_str().to_owned()]);
        let probe = pgs_process(&probe, &args, deadline, cancel).await?;
        if !pgs_track_matches(&probe, index) {
            return Err(failure(None, "pgs_track_mismatch", "Selected index is not a PGS subtitle track"));
        }
        let extracted = workspace.path().join("selected.sup");
        let mut args: Vec<OsString> = ["-v","error","-nostdin","-n","-protocol_whitelist","file",
            "-copyts","-start_at_zero","-i"].into_iter().map(Into::into).collect();
        args.extend([request.reference.as_os_str().to_owned(), "-map".into(), format!("0:{index}").into(),
            "-c:s".into(), "copy".into(), "-f".into(), "sup".into(),
            "-fs".into(), pgs::MAX_BYTES.to_string().into(), extracted.as_os_str().to_owned()]);
        pgs_process(&encoder, &args, deadline, cancel).await?;
        if std::fs::metadata(&extracted).is_ok_and(|metadata| metadata.len() >= pgs::MAX_BYTES) {
            return Err(failure(None, "pgs_output_limit", "Extracted PGS exceeds the 64 MiB limit"));
        }
        extracted
    } else {
        request.reference.clone()
    };
    let staged = workspace.path().join("pgs-reference.srt");
    let target = staged.clone();
    let prepare = tokio::task::spawn_blocking(move || {
        pgs::prepare(&input, &target).map(|_| workspace)
    });
    let workspace = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(json!({"state":"cancelled"})),
        result = tokio::time::timeout_at(deadline, prepare) => match result {
            Ok(Ok(Ok(workspace))) => workspace,
            Ok(Ok(Err(message))) => return Err(failure(None, "invalid_pgs_reference", message)),
            Ok(Err(_)) => return Err(failure(None, "pgs_staging_failed", "Could not prepare the PGS reference")),
            Err(_) => return Err(failure(None, "sync_timeout", "PGS preparation exceeded the shared deadline")),
        },
    };
    request.reference = staged;
    request.video = false;
    Ok(Some(workspace))
}

fn pgs_track_matches(probe: &[u8], index: u32) -> bool {
    serde_json::from_slice::<Value>(probe).is_ok_and(|report| {
        matches!(report["streams"].as_array().map(Vec::as_slice), Some([stream])
            if stream["index"].as_u64() == Some(u64::from(index))
                && stream["codec_type"] == "subtitle" && stream["codec_name"] == "hdmv_pgs_subtitle")
    })
}

#[cfg(test)]
#[test]
fn probe_must_confirm_the_exact_pgs_track() {
    let pgs = br#"{"streams":[{"index":4,"codec_type":"subtitle","codec_name":"hdmv_pgs_subtitle"}]}"#;
    assert!(pgs_track_matches(pgs, 4));
    assert!(!pgs_track_matches(pgs, 3));
    assert!(!pgs_track_matches(br#"{"streams":[{"index":4,"codec_type":"subtitle","codec_name":"ass"}]}"#, 4));
    assert!(!pgs_track_matches(br#"{"streams":[]}"#, 4));
}

async fn pgs_process(
    executable: &Path,
    args: &[OsString],
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, Value> {
    match sync_engines::invoke(executable, args, deadline, cancel).await {
        Process::Exited(status, output, _) if status.success() => Ok(output),
        Process::Cancelled => Err(json!({"state":"cancelled"})),
        Process::TimedOut => Err(failure(None, "sync_timeout", "PGS extraction exceeded the shared deadline")),
        _ => Err(failure(None, "pgs_extraction_failed", "Could not read the selected local PGS track")),
    }
}

impl Request {
    fn parse(value: &Value) -> Result<Self, String> {
        Self::parse_with_pending_video(value, false)
    }

    fn parse_with_pending_video(value: &Value, pending_video: bool) -> Result<Self, String> {
        let keys = [
            "subtitle_path",
            "video_path",
            "reference_subtitle_path",
            "output_path",
            "reference_stream",
            "reference_pgs_stream_index",
            "tool",
            "timeout_seconds",
        ];
        if !value.as_object().is_some_and(|m| {
            m.contains_key("subtitle_path") && m.keys().all(|key| keys.contains(&key.as_str()))
        }) {
            return Err("Missing or unknown operation fields".into());
        }
        let video = value.get("video_path").is_some();
        if video == value.get("reference_subtitle_path").is_some() {
            return Err("Supply exactly one video_path or reference_subtitle_path".into());
        }
        let path = |field: &str| {
            value[field]
                .as_str()
                .filter(|s| !s.contains('\0'))
                .map(PathBuf::from)
                .filter(|path| {
                    path.is_file()
                        || pending_video
                            && field == "video_path"
                            && path.is_absolute()
                            && path.parent().is_some_and(Path::is_dir)
                })
                .ok_or_else(|| format!("{field} must name an existing local file"))
        };
        let subtitle = path("subtitle_path")?;
        let reference = path(if video {
            "video_path"
        } else {
            "reference_subtitle_path"
        })?;
        let reference = if pending_video && video {
            reference
        } else {
            reference
                .canonicalize()
                .map(|path| display_path(&path))
                .map(PathBuf::from)
                .map_err(|_| "Could not resolve synchronization reference")?
        };
        let selected = value.get("tool").map_or(Some("auto"), Value::as_str);
        let engine = match selected {
            Some("auto") => None,
            Some(tool) => Some(
                Engine::parse(tool)
                    .ok_or("tool must be auto, alass, lapse, ffsubsync or autosubsync")?,
            ),
            None => return Err("tool must be auto, alass, lapse, ffsubsync or autosubsync".into()),
        };
        let stream = if let Some(value) = value.get("reference_stream") {
            let stream=value.as_str().filter(|name|video && matches!(engine,None|Some(Engine::Ffsubsync))
                && name.split_once(':').is_some_and(|(kind,digits)|matches!(kind,"a"|"s")
                    && (1..=4).contains(&digits.len())&&digits.bytes().all(|b|b.is_ascii_digit())))
                .ok_or("reference_stream requires a local video and ffsubsync/auto; use a:0 or s:0 (zero-based within kind)")?;
            Some(stream.to_owned())
        } else {
            None
        };
        let pgs_index = value.get("reference_pgs_stream_index")
            .map(|value| value.as_u64()
                .filter(|index| *index <= 65535 && video && stream.is_none())
                .map(|index| index as u32)
                .ok_or("reference_pgs_stream_index requires video_path, a global index 0..65535 and no reference_stream"))
            .transpose()?;
        let seconds = value
            .get("timeout_seconds")
            .map_or(Some(540), Value::as_u64)
            .filter(|n| (1..=540).contains(n))
            .ok_or("timeout_seconds must be 1..540")?;
        let format =
            document::extension(&subtitle).ok_or("Use a text subtitle: srt, ass, ssa or vtt")?;
        if engine == Some(Engine::Autosubsync) && (!video || pgs_index.is_some() || format != "srt") {
            return Err("autosubsync requires a video/audio reference and an SRT subtitle; use alass, lapse or ffsubsync for subtitle references".into());
        }
        let output = match value.get("output_path") {
            None | Some(Value::Null) => default_output(&subtitle, ".synced"),
            Some(v) => PathBuf::from(
                v.as_str()
                    .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
                    .ok_or("Invalid output_path")?,
            ),
        };
        if !output
            .symlink_metadata()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            || document::extension(&output) != Some(format)
            || !output_parent(&output).is_dir()
        {
            return Err("output_path must be a new file in an existing directory, preserving the subtitle extension".into());
        }
        let engines = if let Some(engine) = engine {
            vec![engine]
        } else if stream.is_some() {
            vec![Engine::Ffsubsync]
        } else {
            vec![Engine::Lapse, Engine::Alass]
        };
        Ok(Self {
            subtitle,
            reference,
            output,
            format,
            video,
            stream,
            pgs_index,
            engines,
            seconds,
        })
    }
}

#[cfg(windows)]
pub(crate) fn validate_watch_sync(value: &Value) -> Result<(), String> {
    Request::parse_with_pending_video(value, true).map(|_| ())
}

fn display_path(path: &Path) -> String {
    let path = path.to_string_lossy();
    if let Some(tail) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{tail}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned()
    }
}

fn failure(tool: Option<Engine>, code: &str, message: &str) -> Value {
    let mut result =
        json!({"success":false,"state":"failed","error":{"code":code,"message":message}});
    if let Some(tool) = tool {
        result["tool"] = json!(tool.name());
    }
    result
}

fn no_reference() -> Value {
    json!({"verdict":"uncertain","reason":"no_independent_subtitle_reference","whole_track_verified":false})
}

struct Source {
    text: String,
    encoding: Encoding,
}
struct Attempt {
    result: Value,
    output: Option<Vec<u8>>,
    verification: Value,
}

impl Attempt {
    fn report(result: Value) -> Self {
        Self {
            result,
            output: None,
            verification: no_reference(),
        }
    }
}

async fn synchronize(
    request: Arc<Request>,
    skill: &Path,
    python: &Path,
    profile: &Path,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Value {
    let engines =
        match sync_engines::discover(&request.engines, profile, skill, python, deadline, cancel)
            .await
        {
            Ok(engines) => engines,
            Err((code, message)) => return local_job::failure(OPERATION, code, message),
        };
    if cancel.is_cancelled() {
        return json!({"state":"cancelled"});
    }
    if Instant::now() >= deadline {
        return failure(
            None,
            "sync_timeout",
            "Shared synchronization deadline expired",
        );
    }
    if engines.is_empty() {
        return json!({"success":false,"state":"needs_dependency",
        "error":{"code":"sync_tool_unavailable","message":sync_engines::UNAVAILABLE}});
    }
    let paths = Arc::clone(&request);
    let source = tokio::task::spawn_blocking(move || {
        let (text, encoding) = document::read(&paths.subtitle)?;
        document::ordered_cues(&text, paths.format)?;
        Ok::<_, String>(Arc::new(Source { text, encoding }))
    })
    .await;
    let source = match source {
        Ok(Ok(value)) => Some(value),
        _ => None,
    };
    let mut attempts = Vec::new();
    let mut best = None;
    let count = engines.len();
    let mut last = failure(
        None,
        "sync_timeout",
        "Shared synchronization deadline expired",
    );
    for (index, engine) in engines.iter().enumerate() {
        let now = Instant::now();
        if cancel.is_cancelled() {
            return json!({"state":"cancelled","attempts":attempts});
        }
        if now >= deadline {
            break;
        }
        let budget =
            (deadline.saturating_duration_since(now).as_secs() / (count - index) as u64).max(1);
        let attempt = if let Some(source) = source.as_ref() {
            run_attempt(
                Arc::clone(&request),
                Arc::clone(source),
                engine,
                (now + Duration::from_secs(budget)).min(deadline),
                cancel,
            )
            .await
        } else {
            Attempt::report(failure(
                None,
                "invalid_subtitle",
                "Input must contain valid UTF-8/UTF-16 timed text; convert legacy encodings on a copy first",
            ))
        };
        if attempt.result["state"] == "cancelled" {
            return json!({"state":"cancelled","attempts":attempts});
        }
        attempts.push(json!({"tool":engine.engine.name(),"state":attempt.result["state"],"error":attempt.result["error"],
            "engine_assessment":attempt.result["engine_assessment"],"verification":attempt.verification}));
        last = attempt.result.clone();
        if attempt.output.is_some() {
            let compatible = attempt.verification["verdict"] == "compatible_samples";
            let solid = engine.engine != Engine::Lapse
                || attempt.result["engine_assessment"]["verdict"] == "solid";
            let accepted = compatible || (request.video && solid);
            if best.is_none() || accepted {
                best = Some(attempt);
            }
            if accepted {
                break;
            }
        }
    }
    if let Some(Attempt {
        mut result,
        output: Some(output),
        verification,
    }) = best
    {
        let target = request.output.clone();
        let result_path = target.clone();
        let signal = cancel.clone();
        let publish = tokio::task::spawn_blocking(move || {
            if signal.is_cancelled() {
                return Err(json!({"state":"cancelled"}));
            }
            if Instant::now() >= deadline {
                return Err(failure(
                    None,
                    "sync_timeout",
                    "Shared synchronization deadline expired",
                ));
            }
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&target)
                .map_err(|error| {
                    local_job::failure(
                        OPERATION,
                        if error.kind() == std::io::ErrorKind::AlreadyExists {
                            "FileExistsError"
                        } else {
                            "OSError"
                        },
                        if error.kind() == std::io::ErrorKind::AlreadyExists {
                            "FileExistsError"
                        } else {
                            "OSError"
                        },
                    )
                })?;
            if file.write_all(&output).is_err() {
                drop(file);
                let _ = fs::remove_file(&target);
                return Err(local_job::failure(
                    OPERATION,
                    "OSError",
                    "Could not publish a new synchronized subtitle",
                ));
            }
            Ok(())
        })
        .await;
        match publish {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                last = error;
                last["attempts"] = json!(attempts);
                return last;
            }
            Err(_) => {
                return local_job::failure(
                    OPERATION,
                    "OSError",
                    "Could not publish a new synchronized subtitle",
                );
            }
        }
        result["output_file"] = json!(result_path);
        result["timing_status"] = json!(if verification["verdict"] == "compatible_samples" {
            "compatible_samples"
        } else {
            "adjusted_unverified"
        });
        result["verification"] = verification;
        result["whole_track_verified"] = json!(false);
        last = result;
    }
    if !attempts.is_empty() {
        last["attempts"] = json!(attempts);
    }
    last
}

struct Staged {
    _temporary: TempDir,
    source: PathBuf,
    output: PathBuf,
    reference: PathBuf,
}

async fn run_attempt(
    request: Arc<Request>,
    source: Arc<Source>,
    engine: &Installed,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Attempt {
    let name = engine.engine;
    let paths = Arc::clone(&request);
    let original = Arc::clone(&source);
    let staged = tokio::task::spawn_blocking(move || prepare(&paths, &original, name)).await;
    let staged = match staged {
        Ok(Ok(paths)) => paths,
        Ok(Err(message)) => {
            return Attempt::report(failure(Some(name), "sync_engine_unavailable", &message));
        }
        Err(_) => {
            return Attempt::report(failure(
                Some(name),
                "sync_engine_unavailable",
                "Engine could not start; original preserved",
            ));
        }
    };
    let actual = engine
        .run(
            &staged.reference,
            &staged.source,
            &staged.output,
            request.stream.as_deref(),
            request.video,
            deadline,
            cancel,
        )
        .await;
    let (status, stdout, stderr) = match actual {
        Ok(Process::Exited(status, out, err)) => (status, out, err),
        Ok(Process::Cancelled) => return Attempt::report(json!({"state":"cancelled"})),
        Ok(Process::TimedOut) => {
            return Attempt::report(failure(
                Some(name),
                "sync_timeout",
                "Synchronization exceeded its deadline; original preserved",
            ));
        }
        Ok(Process::Unavailable) => {
            return Attempt::report(failure(
                Some(name),
                "sync_engine_unavailable",
                "Engine could not start; original preserved",
            ));
        }
        Err(message) => {
            return Attempt::report(local_job::failure(OPERATION, "ValueError", message));
        }
    };
    let assessment = if name == Engine::Lapse {
        sync_engines::lapse_assessment(&stdout, &stderr)
    } else {
        Value::Null
    };
    if name == Engine::Lapse
        && (status.code() == Some(3)
            || !matches!(
                assessment["verdict"].as_str(),
                Some("solid" | "not_reported")
            ))
    {
        return Attempt::report(
            json!({"success":false,"state":"uncertain","tool":name.name(),"exit_code":status.code(),
            "engine_assessment":assessment,"error":{"code":"sync_uncertain","message":"LAPSE did not report a solid alignment; original preserved"}}),
        );
    }
    if !status.success() || !staged.output.is_file() {
        let mut error = failure(
            Some(name),
            "sync_engine_failed",
            "Engine did not successfully create a new subtitle",
        );
        error["exit_code"] = json!(status.code());
        return Attempt::report(error);
    }
    tokio::task::spawn_blocking(move || {
        validate_result(&request, &source, &staged.output, name, assessment)
    })
    .await
    .unwrap_or_else(|_| {
        Attempt::report(failure(
            Some(name),
            "invalid_sync_output",
            "Output did not preserve valid subtitle cues and text",
        ))
    })
}

fn prepare(request: &Request, source: &Source, engine: Engine) -> Result<Staged, String> {
    let root = tempfile::Builder::new()
        .prefix("torrentx-sync-")
        .tempdir_in(output_parent(&request.output))
        .map_err(|_| "Engine could not start; original preserved")?;
    let staged_source = root
        .path()
        .join("input")
        .with_extension(request.subtitle.extension().expect("validated subtitle"));
    let output = root
        .path()
        .join("output")
        .with_extension(request.output.extension().expect("validated output"));
    fs::write(
        &staged_source,
        document::encode(&source.text, source.encoding),
    )
    .map_err(|_| "Could not stage the chosen subtitle")?;
    let reference = if engine == Engine::Alass
        && !request.video
        && document::extension(&request.reference) == Some("srt")
    {
        let (text, _) = document::read(&request.reference)?;
        let rows = document::ordered_cues(&text, "srt")?;
        let content = strict_srt(&rows)?;
        let prepared = root.path().join("alass-reference.srt");
        fs::write(&prepared, content).map_err(|_| "Could not stage the reference subtitle")?;
        prepared
    } else {
        request.reference.clone()
    };
    Ok(Staged {
        _temporary: root,
        source: staged_source,
        output,
        reference,
    })
}

fn strict_srt(rows: &[TextCue<'_>]) -> Result<String, String> {
    let mut output = Vec::new();
    for row in rows {
        let dialogue = row
            .dialogue
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if dialogue.is_empty() {
            continue;
        }
        let start = document::format_time(row.start, "00:00:00,000")?;
        let end = document::format_time(row.end, "00:00:00,000")?;
        output.push(format!(
            "{}\n{start} --> {end}\n{dialogue}",
            output.len() + 1
        ));
    }
    if output.is_empty() {
        return Err("Reference subtitle contains no dialogue cues".into());
    }
    Ok(output.join("\n\n") + "\n")
}

fn validate_result(
    request: &Request,
    source: &Source,
    staged: &Path,
    engine: Engine,
    assessment: Value,
) -> Attempt {
    let validated = (|| {
        let before = document::ordered_cues(&source.text, request.format)?;
        let (raw, _) = document::read(staged)?;
        let adjusted = document::ordered_cues(&raw, request.format)?;
        if before.len() != adjusted.len()
            || before
                .iter()
                .zip(&adjusted)
                .any(|(a, b)| !cue_text_matches(a.dialogue, b.dialogue, engine))
        {
            return Err("Cue text or count changed".to_owned());
        }
        let text = document::retime_with_cues(&source.text, &before, &adjusted)?;
        let after = document::ordered_cues(&text, request.format)?;
        if before.len() != after.len()
            || before
                .iter()
                .zip(&after)
                .any(|(a, b)| a.dialogue != b.dialogue)
        {
            return Err("Cue text or count changed".to_owned());
        }
        let reference_kind = if !request.video {
            "subtitle"
        } else if request
            .stream
            .as_deref()
            .is_some_and(|s| s.starts_with("s:"))
        {
            "embedded_subtitle"
        } else if engine == Engine::Ffsubsync {
            "video_audio"
        } else {
            "video_engine_default"
        };
        let round = |value: f64| (value * 1000.0).round_ties_even() / 1000.0;
        let mut positions = vec![0, before.len() / 2, before.len() - 1];
        positions.dedup();
        let offsets = positions
            .into_iter()
            .map(|index| {
                json!({"cue":index+1,"start_delta":round(after[index].start-before[index].start),
            "end_delta":round(after[index].end-before[index].end)})
            })
            .collect::<Vec<_>>();
        let verification = if request.video {
            no_reference()
        } else {
            verify_reference(&after, &request.reference)
        };
        let result = json!({"success":true,"state":"completed","tool":engine.name(),"engine_assessment":assessment,
            "timing_status":"adjusted_unverified","reference_kind":reference_kind,
            "reference_stream":if request.video&&engine==Engine::Ffsubsync{Some(request.stream.as_deref().unwrap_or("a:0"))}else{None},
            "reference_scope":"whole_reference","cue_count":after.len(),"original_preserved":true,
            "changed_cues":before.iter().zip(&after).filter(|(a,b)|a.start!=b.start||a.end!=b.end).count(),
            "sampled_offsets_seconds":offsets,
            "note":"Engine execution and cue preservation verified; whole-work dialogue alignment and translation quality still require review"});
        Ok(Attempt {
            result,
            output: Some(document::encode(&text, source.encoding)),
            verification,
        })
    })();
    validated.unwrap_or_else(|_: String| {
        Attempt::report(failure(
            Some(engine),
            "invalid_sync_output",
            "Output did not preserve valid subtitle cues and text",
        ))
    })
}

fn cue_text_matches(a: &str, b: &str, engine: Engine) -> bool {
    if a == b {
        return true;
    }
    let (a, b) = (a.replace("\r\n", "\n"), b.replace("\r\n", "\n"));
    if a == b {
        return true;
    }
    // alass may trim horizontal padding at line ends. Restore the original
    // document's exact dialogue even when this comparison permits that trim.
    engine == Engine::Alass
        && a.split('\n')
            .map(|line| line.trim_end_matches([' ', '\t']))
            .eq(b.split('\n').map(|line| line.trim_end_matches([' ', '\t'])))
}

fn verify_reference(candidate: &[TextCue<'_>], reference: &Path) -> Value {
    let rows = (|| {
        let (text, _) = document::read(reference).ok()?;
        Some(
            document::ordered_cues(&text, document::extension(reference)?)
                .ok()?
                .iter()
                .map(|row| row.start)
                .collect::<Vec<_>>(),
        )
    })()
    .unwrap_or_default();
    independent_samples(candidate, &rows)
}

fn independent_samples(candidate: &[TextCue<'_>], reference: &[f64]) -> Value {
    let uncertain =
        |reason: &str| json!({"verdict":"uncertain","reason":reason,"whole_track_verified":false});
    if reference.len() < 12 || candidate.len() < 12 {
        return uncertain("insufficient_reference_coverage");
    }
    let low = reference.iter().copied().fold(f64::INFINITY, f64::min);
    let high = reference.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if high - low < 30.0 {
        return uncertain("insufficient_reference_coverage");
    }
    let mut starts = candidate.iter().map(|cue| cue.start).collect::<Vec<_>>();
    starts.sort_by(f64::total_cmp);
    let fraction = |times: &[f64], offset: f64| {
        let hits = times
            .iter()
            .filter(|&&target| {
                let at = starts.partition_point(|value| *value < target - offset);
                [at.checked_sub(1), Some(at)]
                    .into_iter()
                    .flatten()
                    .any(|index| {
                        starts
                            .get(index)
                            .is_some_and(|start| (*start + offset - target).abs() <= 0.35)
                    })
            })
            .count();
        hits as f64 / times.len() as f64
    };
    let mut compatible = true;
    let mut windows = Vec::new();
    let span = (high - low) / 3.0;
    for i in 0..3 {
        let start = low + i as f64 * span;
        let end = start + span;
        let times = reference
            .iter()
            .copied()
            .filter(|&time| time >= start && time < end + if i == 2 { 1.0 } else { 0.0 })
            .collect::<Vec<_>>();
        if times.len() < 4 {
            return uncertain("sparse_reference_window");
        }
        let score = fraction(&times, 0.0);
        let alternative = [-30., -10., -3., -1., 1., 3., 10., 30.]
            .into_iter()
            .map(|offset| fraction(&times, offset))
            .fold(0.0, f64::max);
        let margin = score - alternative;
        compatible &= score >= 0.7 && margin >= 0.1;
        windows.push(json!({"start":start,"end":end,"cues":times.len(),"onset_match_fraction":score,"alternative_margin":margin}));
    }
    json!({"verdict":if compatible{"compatible_samples"}else{"uncertain"},"windows":windows,
        "basis":"Three reference onset windows; score is not a verified dialogue percentage","whole_track_verified":false})
}
