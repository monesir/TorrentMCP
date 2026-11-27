//! Lossless MKV assembly with a shared reservation and exclusive publication.
use super::{
    local_job::{self, Job},
    status, storage,
};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, time::Instant};
use tokio_util::sync::CancellationToken;

const OPERATION: &str = "media_mux";
const DEADLINE: &str = "Media operation exceeded its shared deadline";
const MAX_PROBE: usize = 4 * 1024 * 1024;
const BUFFER_SIZE: usize = 1024 * 1024;

struct Subtitle {
    path: PathBuf,
    language: String,
    title: String,
}
struct Request {
    video: PathBuf,
    output: PathBuf,
    items: Vec<Subtitle>,
    directories: Vec<PathBuf>,
    seconds: u64,
    sidecar: bool,
}

pub(super) async fn execute(
    arguments: Value,
    ffprobe: &Path,
    skill: &Path,
    profile: Option<&Path>,
    cancel: CancellationToken,
) -> Value {
    let request = match tokio::task::spawn_blocking(move || Request::parse(&arguments)).await {
        Ok(Ok(request)) => request,
        Ok(Err(message)) => return failure("ValueError", &message),
        Err(_) => return failure("OSError", "Could not validate media paths"),
    };
    if cancel.is_cancelled() {
        return json!({"state":"cancelled"});
    }
    let profile = profile
        .map(Path::to_path_buf)
        .or_else(status::config_directory);
    let config = profile.clone();
    let job =
        match tokio::task::spawn_blocking(move || Job::start(OPERATION, config.as_deref())).await {
            Ok(Ok(job)) => job,
            Ok(Err(error)) => return error,
            Err(_) => return failure("OSError", "Could not create the local execution record"),
        };
    let outcome = mux(
        request,
        ffprobe,
        skill,
        &profile.expect("a job requires local configuration"),
        &cancel,
    )
    .await;
    tokio::task::spawn_blocking(move || job.finish(outcome))
        .await
        .unwrap_or_else(|_| failure("OSError", "Could not save the media operation result"))
}

fn failure(code: &str, message: &str) -> Value {
    local_job::failure(OPERATION, code, message)
}

impl Request {
    fn parse(args: &Value) -> Result<Self, String> {
        let keys = [
            "video_path",
            "output_path",
            "subtitles",
            "working_directories",
            "timeout_seconds",
            "on_insufficient_space",
        ];
        if !args.as_object().is_some_and(|map| {
            ["video_path", "output_path", "subtitles"]
                .iter()
                .all(|key| map.contains_key(*key))
                && map.keys().all(|key| keys.contains(&key.as_str()))
        }) {
            return Err("Missing or unknown operation fields".into());
        }
        let video = args["video_path"]
            .as_str()
            .map(Path::new)
            .filter(|path| path.is_file())
            .ok_or("video_path must name an existing local video")?
            .canonicalize()
            .map_err(|_| "video_path must name an existing local video")?;
        let error = "output_path must be a NEW absolute .mkv in an existing directory";
        let output = args["output_path"]
            .as_str()
            .map(Path::new)
            .filter(|path| {
                path.is_absolute()
                    && path
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"))
                    && path.parent().is_some_and(Path::is_dir)
                    && path
                        .symlink_metadata()
                        .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
            })
            .ok_or(error)?;
        let parent = output
            .parent()
            .ok_or(error)?
            .canonicalize()
            .map_err(|_| error)?;
        let output = parent.join(output.file_name().ok_or(error)?);
        let items = args["subtitles"]
            .as_array()
            .filter(|items| (1..=8).contains(&items.len()))
            .ok_or("Choose 1..8 subtitle records explicitly")?;
        let items = items
            .iter()
            .map(Subtitle::parse)
            .collect::<Result<Vec<_>, _>>()?;
        let seconds = args
            .get("timeout_seconds")
            .map_or(Some(300), Value::as_u64)
            .filter(|n| (1..=1800).contains(n))
            .ok_or("timeout_seconds must be 1..1800")?;
        let sidecar = match args
            .get("on_insufficient_space")
            .map_or(Some("fail"), Value::as_str)
        {
            Some("fail") => false,
            Some("sidecar") => true,
            _ => return Err("on_insufficient_space must be fail or sidecar".into()),
        };
        let directories = if let Some(value) = args.get("working_directories") {
            let error = "working_directories must be existing absolute directories";
            value
                .as_array()
                .filter(|folders| folders.len() <= 32)
                .ok_or(error)?
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(PathBuf::from)
                        .filter(|path| path.is_absolute() && path.is_dir())
                        .ok_or(error)
                })
                .collect::<Result<Vec<_>, _>>()?
        } else {
            Vec::new()
        };
        Ok(Self {
            video,
            output,
            items,
            directories,
            seconds,
            sidecar,
        })
    }
}

impl Subtitle {
    fn parse(value: &Value) -> Result<Self, String> {
        if !value.as_object().is_some_and(|item| {
            item.contains_key("path")
                && item.contains_key("language")
                && item
                    .keys()
                    .all(|key| ["path", "language", "title"].contains(&key.as_str()))
        }) {
            return Err("Each subtitle needs path and language; optional title".into());
        }
        let path = value["path"]
            .as_str()
            .map(PathBuf::from)
            .filter(|path| path.is_file())
            .ok_or("Selected subtitle file does not exist")?;
        crate::media::subtitles::validate_mux_file(&path)?;
        let language = value["language"]
            .as_str()
            .filter(|tag| {
                (2..=3).contains(&tag.len()) && tag.bytes().all(|c| c.is_ascii_lowercase())
            })
            .ok_or("Use ISO subtitle language tags")?;
        let title = value
            .get("title")
            .map_or(Some(""), Value::as_str)
            .filter(|title| !title.bytes().any(|c| c < 32))
            .ok_or("Invalid subtitle title")?;
        Ok(Self {
            path,
            language: language.to_owned(),
            title: title.to_owned(),
        })
    }

    fn language(&self) -> &str {
        match self.language.as_str() {
            "ar" => "ara",
            "en" => "eng",
            "ja" => "jpn",
            "fr" => "fra",
            "de" => "deu",
            "es" => "spa",
            other => other,
        }
    }
}

struct Layout {
    work: PathBuf,
    destination: PathBuf,
    estimated: u64,
    cross_volume: bool,
}

fn choose_layout(request: &Request) -> std::io::Result<(u64, Option<Layout>)> {
    let mut estimated = request
        .video
        .metadata()?
        .len()
        .saturating_add(2 * 1024 * 1024);
    for item in &request.items {
        estimated = estimated.saturating_add(item.path.metadata()?.len());
    }
    let target = request.output.parent().expect("validated output parent");
    let (volume, space) = storage::volume_and_free(target)?;
    if space < estimated {
        return Ok((estimated, None));
    }
    for folder in std::iter::once(target).chain(request.directories.iter().map(PathBuf::as_path)) {
        let Ok((working_volume, space)) = storage::volume_and_free(folder) else {
            continue;
        };
        let cross_volume = working_volume != volume;
        if space >= estimated.saturating_mul(if cross_volume { 1 } else { 2 }) {
            return Ok((
                estimated,
                Some(Layout {
                    work: folder.to_owned(),
                    destination: target.to_owned(),
                    estimated,
                    cross_volume,
                }),
            ));
        }
    }
    Ok((estimated, None))
}

struct Reservations {
    profile: PathBuf,
    ids: Vec<String>,
}

impl Reservations {
    fn reserve(layout: &Layout, profile: &Path, cancel: &CancellationToken) -> Result<Self, Value> {
        let mut active = Self {
            profile: profile.to_owned(),
            ids: Vec::new(),
        };
        let needed = layout
            .estimated
            .saturating_mul(if layout.cross_volume { 1 } else { 2 });
        let mut requests = vec![(layout.work.clone(), needed)];
        if layout.cross_volume {
            requests.push((layout.destination.clone(), layout.estimated));
        }
        for (folder, size) in requests {
            let record = storage::reserve_mux(profile, folder, size, cancel)
                .map_err(|message| failure("ValueError", &message))?;
            let Some(id) = record["reservation_id"].as_str() else {
                return Err(record);
            };
            active.ids.push(id.to_owned());
        }
        Ok(active)
    }

    fn release(&mut self) -> bool {
        let mut success = true;
        for id in std::mem::take(&mut self.ids) {
            success &= storage::release_mux(&self.profile, id).is_ok();
        }
        success
    }
}

impl Drop for Reservations {
    fn drop(&mut self) {
        self.release();
    }
}

async fn mux(
    request: Request,
    ffprobe: &Path,
    skill: &Path,
    profile: &Path,
    cancel: &CancellationToken,
) -> Value {
    let (request, layout) = match tokio::task::spawn_blocking(move || {
        let layout = choose_layout(&request);
        (request, layout)
    })
    .await
    {
        Ok((request, Ok(layout))) => (request, layout),
        _ => return failure("OSError", "Could not check media staging space"),
    };
    let (estimated, layout) = layout;
    let Some(layout) = layout else {
        if request.sidecar {
            let cancel = cancel.clone();
            return tokio::task::spawn_blocking(move || copy_sidecars(&request, &cancel))
                .await
                .unwrap_or_else(|_| failure("OSError", "Could not save the selected sidecars"));
        }
        return json!({"state":"insufficient_space","originals_preserved":true,"required_staging_bytes":estimated,
            "reason":"Need room for a verified output while keeping original video"});
    };
    let runtime = skill
        .ancestors()
        .nth(2)
        .map(|root| root.join("runtime/media"));
    let probe = locate("ffprobe", Some(ffprobe), runtime.as_deref());
    let encoder = locate("ffmpeg", None, runtime.as_deref());
    let (Some(probe), Some(encoder)) = (probe, encoder) else {
        return json!({"state":"needs_dependency","error":{"code":"mux_tools_unavailable","message":"Install ffmpeg and ffprobe; no files changed"}});
    };
    let profile = profile.to_owned();
    let signal = cancel.clone();
    let (layout, mut active) = match tokio::task::spawn_blocking(move || {
        let result = Reservations::reserve(&layout, &profile, &signal);
        (layout, result)
    })
    .await
    {
        Ok((layout, Ok(active))) => (layout, active),
        Ok((_, Err(result))) => return result,
        Err(_) => return failure("OSError", "Could not reserve storage for the mux"),
    };
    let mut outcome = mux_reserved(&request, &layout, &probe, &encoder, cancel).await;
    if !tokio::task::spawn_blocking(move || active.release())
        .await
        .unwrap_or(false)
    {
        outcome["reservation_release_failed"] = json!(true);
    }
    outcome
}

fn locate(name: &str, explicit: Option<&Path>, runtime: Option<&Path>) -> Option<PathBuf> {
    let basename = format!("{name}.exe");
    explicit
        .filter(|path| path.is_file())
        .map(Path::to_path_buf)
        .or_else(|| {
            runtime
                .map(|root| root.join(&basename))
                .filter(|path| path.is_file())
        })
        .or_else(|| {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|path| path.join(&basename))
                .find(|path| path.is_file())
        })
}

async fn mux_reserved(
    request: &Request,
    layout: &Layout,
    probe: &Path,
    encoder: &Path,
    cancel: &CancellationToken,
) -> Value {
    let output = async {
        let deadline = Instant::now() + Duration::from_secs(request.seconds);
        let scratch = Scratch::new(&layout.work).map_err(file_error)?;
        let before = probe_streams(probe, &request.video, deadline, cancel).await?;
        let subtitle_count = before
            .iter()
            .filter(|stream| stream["codec_type"] == "subtitle")
            .count();
        let args = ffmpeg_args(request, subtitle_count, &scratch.file);
        run(encoder, &args, false, deadline, cancel).await?;
        let after = probe_streams(probe, &scratch.file, deadline, cancel).await?;
        verify_streams(&before, &after, &request.items)?;
        let target = request.output.clone();
        let cross_volume = layout.cross_volume;
        let signal = cancel.clone();
        tokio::task::spawn_blocking(move || {
            publish(scratch, &target, cross_volume, deadline, &signal)
        })
        .await
        .map_err(|_| failure("OSError", "Could not publish mux result"))??;
        Ok::<_, Value>(
            json!({"state":"completed","success":true,"output_file":storage::display_path(&request.output),
            "tool":"ffmpeg_stream_copy","subtitle_tracks_added":request.items.len(),"streams_verified":true,
            "originals_preserved":true,"timing_status":"unknown","full_file_integrity_verified":false,
            "cross_volume_scratch":layout.cross_volume}),
        )
    };
    output.await.unwrap_or_else(|error| error)
}

fn ffmpeg_args(request: &Request, subtitle_count: usize, result: &Path) -> Vec<OsString> {
    let mut args = ["-nostdin", "-v", "error", "-n", "-i"]
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    args.push(storage::display_path(&request.video).into());
    for item in &request.items {
        args.extend([OsString::from("-i"), item.path.as_os_str().to_owned()]);
    }
    args.extend([OsString::from("-map"), "0".into()]);
    for index in 0..request.items.len() {
        args.extend([OsString::from("-map"), format!("{}:0", index + 1).into()]);
    }
    args.extend([OsString::from("-c"), "copy".into()]);
    for (index, item) in request.items.iter().enumerate() {
        let track = subtitle_count + index;
        let metadata = format!("-metadata:s:s:{track}");
        args.extend([
            metadata.clone().into(),
            format!("language={}", item.language()).into(),
            metadata.into(),
            format!("title={}", item.title).into(),
            format!("-disposition:s:{track}").into(),
            "0".into(),
        ]);
    }
    args.push(storage::display_path(result).into());
    args
}

fn file_error(error: std::io::Error) -> Value {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        failure("FileExistsError", "FileExistsError")
    } else {
        failure("OSError", "OSError")
    }
}

fn check_deadline(deadline: Instant, cancel: &CancellationToken) -> Result<(), Value> {
    if cancel.is_cancelled() {
        return Err(json!({"state":"cancelled"}));
    }
    if Instant::now() >= deadline {
        return Err(failure("ValueError", DEADLINE));
    }
    Ok(())
}

async fn run(
    program: &Path,
    args: &[OsString],
    capture: bool,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, Value> {
    check_deadline(deadline, cancel)?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(if capture {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .creation_flags(0x0800_0000)
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| failure("ValueError", "Media tool failed; originals preserved"))?;
    let mut stdout = child.stdout.take();
    let work = async {
        let mut result = Vec::new();
        if let Some(stdout) = stdout.as_mut() {
            stdout
                .take(MAX_PROBE as u64 + 1)
                .read_to_end(&mut result)
                .await
                .map_err(|_| failure("ValueError", "Media tool failed; originals preserved"))?;
            if result.len() > MAX_PROBE {
                return Err(failure("ValueError", "Media tool response exceeds limit"));
            }
        }
        let status = child.wait().await.map_err(file_error)?;
        if !status.success() {
            return Err(failure(
                "ValueError",
                "Media tool failed; originals preserved",
            ));
        }
        Ok(result)
    };
    let result = tokio::select! {
        biased;
        _=cancel.cancelled()=>Err(json!({"state":"cancelled"})),
        result=tokio::time::timeout_at(deadline,work)=>result.unwrap_or_else(|_|Err(failure("ValueError",DEADLINE))),
    };
    if result.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    result
}

async fn probe_streams(
    program: &Path,
    file: &Path,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Vec<Value>, Value> {
    let mut args = [
        "-v",
        "error",
        "-show_streams",
        "-show_format",
        "-of",
        "json",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    args.push(storage::display_path(file).into());
    let body = run(program, &args, true, deadline, cancel).await?;
    let mut data: Value =
        serde_json::from_slice(&body).map_err(|_| failure("JSONDecodeError", "JSONDecodeError"))?;
    match data["streams"].take() {
        Value::Array(streams) => Ok(streams),
        _ => Err(failure(
            "ValueError",
            "Media tool did not return a stream manifest",
        )),
    }
}

fn verify_streams(before: &[Value], after: &[Value], items: &[Subtitle]) -> Result<(), Value> {
    if after.len() != before.len() + items.len() {
        return Err(failure(
            "ValueError",
            "Mux verification failed: stream count changed unexpectedly",
        ));
    }
    for (first, last) in before.iter().zip(after) {
        for name in [
            "codec_type",
            "codec_name",
            "width",
            "height",
            "channels",
            "sample_rate",
        ] {
            if first[name] != last[name] {
                return Err(failure(
                    "ValueError",
                    "Mux verification failed: original stream properties changed",
                ));
            }
        }
    }
    if after[before.len()..]
        .iter()
        .zip(items)
        .any(|(stream, item)| {
            stream["codec_type"] != "subtitle" || stream["tags"]["language"] != item.language()
        })
    {
        return Err(failure(
            "ValueError",
            "Mux verification failed: selected subtitle tracks missing",
        ));
    }
    Ok(())
}

struct Scratch {
    dir: PathBuf,
    file: PathBuf,
}

impl Scratch {
    fn new(parent: &Path) -> std::io::Result<Self> {
        let dir = parent.join(format!("torrentx-mux-{}", local_job::next_job_id()));
        fs::create_dir(&dir)?;
        let file = dir.join("result.mkv");
        Ok(Self { dir, file })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.file);
        let _ = fs::remove_dir(&self.dir);
    }
}

fn publish(
    scratch: Scratch,
    target: &Path,
    cross_volume: bool,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<(), Value> {
    check_deadline(deadline, cancel)?;
    let copied = if cross_volume {
        let dest = Scratch::new(target.parent().expect("validated target directory"))
            .map_err(file_error)?;
        let mut source = File::open(&scratch.file).map_err(file_error)?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest.file)
            .map_err(file_error)?;
        let expected = source.metadata().map_err(file_error)?.len();
        let mut count = 0u64;
        let mut buffer = vec![0u8; BUFFER_SIZE];
        loop {
            check_deadline(deadline, cancel)?;
            let bytes = source.read(&mut buffer).map_err(file_error)?;
            if bytes == 0 {
                break;
            }
            output.write_all(&buffer[..bytes]).map_err(file_error)?;
            count += bytes as u64;
        }
        output.sync_all().map_err(file_error)?;
        if count != expected || source.metadata().map_err(file_error)?.len() != expected {
            return Err(failure(
                "ValueError",
                "Incomplete destination copy; original preserved",
            ));
        }
        drop(output);
        Some(dest)
    } else {
        // The verified bytes already live on the target volume. The exclusive
        // hard link publishes them without copying the whole MKV a second time.
        OpenOptions::new()
            .write(true)
            .open(&scratch.file)
            .and_then(|file| file.sync_all())
            .map_err(file_error)?;
        None
    };
    let staged = copied.as_ref().unwrap_or(&scratch);
    check_deadline(deadline, cancel)?;
    fs::hard_link(&staged.file, target).map_err(file_error)
}

fn copy_sidecars(request: &Request, cancel: &CancellationToken) -> Value {
    let mut created = Vec::new();
    let mut outcome = || {
        let stem = request
            .video
            .file_stem()
            .expect("video file has name")
            .to_string_lossy();
        for (index, item) in request.items.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(json!({"state":"cancelled"}));
            }
            let ext = item
                .path
                .extension()
                .expect("validated subtitle extension")
                .to_string_lossy();
            let path = request.video.with_file_name(format!(
                "{stem}.{}.{:02}.{ext}",
                item.language,
                index + 1
            ));
            let mut source = File::open(&item.path)
                .map_err(file_error)?
                .take(8 * 1024 * 1024 + 1);
            let mut bytes = Vec::new();
            source.read_to_end(&mut bytes).map_err(file_error)?;
            if bytes.len() > 8 * 1024 * 1024 {
                return Err(failure("ValueError", "Subtitle exceeds 8 MiB"));
            }
            let mut destination = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(file_error)?;
            created.push(path);
            destination
                .write_all(&bytes)
                .and_then(|_| destination.sync_all())
                .map_err(file_error)?;
        }
        Ok(
            json!({"state":"completed","mode":"sidecar","outputs":created.iter().map(|path|storage::display_path(path)).collect::<Vec<_>>(),
            "originals_preserved":true,"timing_status":"unknown","mux_performed":false}),
        )
    };
    match outcome() {
        Ok(value) => value,
        Err(error) => {
            for path in created {
                let _ = fs::remove_file(path);
            }
            error
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_publish_never_replaces_an_existing_output() {
        let root = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        let target = root.path().join("result.mkv");
        let staged = Scratch::new(root.path()).unwrap();
        let staging_path = staged.dir.clone();
        fs::write(&staged.file, b"verified media bytes").unwrap();
        publish(staged, &target, false, deadline, &cancel).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"verified media bytes");
        assert!(!staging_path.exists());
        let staged = Scratch::new(root.path()).unwrap();
        fs::write(&staged.file, b"other result").unwrap();
        let error = publish(staged, &target, false, deadline, &cancel).unwrap_err();
        assert_eq!(error["error"]["code"], "FileExistsError");
        assert_eq!(fs::read(&target).unwrap(), b"verified media bytes");
    }

    #[test]
    fn verifies_original_stream_properties_and_requested_language() {
        let video = json!({"codec_type":"video","codec_name":"h264","width":1920,"height":1080});
        let subtitle = json!({"codec_type":"subtitle","tags":{"language":"ara"}});
        let item = Subtitle {
            path: "original.srt".into(),
            language: "ar".into(),
            title: "Arabic".into(),
        };
        assert!(
            verify_streams(
                &[video.clone()],
                &[video.clone(), subtitle.clone()],
                std::slice::from_ref(&item)
            )
            .is_ok()
        );
        let mut changed = video.clone();
        changed["width"] = json!(1280);
        assert!(
            verify_streams(
                &[video.clone()],
                &[changed, subtitle.clone()],
                std::slice::from_ref(&item)
            )
            .is_err()
        );
        let mut wrong = subtitle;
        wrong["tags"]["language"] = json!("eng");
        assert!(verify_streams(&[video.clone()], &[video, wrong], &[item]).is_err());
    }
}
