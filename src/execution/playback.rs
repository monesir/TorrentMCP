//! Launch only the selected media and external subtitle files.
mod mpc;
use super::{
    local_job::{self, Job},
    provider_files,
    status,
    storage::display_path,
    torrentio_registry,
    windows_process::InteractiveChild,
};
use serde_json::{Map, Value, json};
use std::{
    collections::HashSet,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

const OPERATION: &str = "play";
const SUBTITLE_EXTENSIONS: [&str; 9] = [
    "srt", "ass", "ssa", "vtt", "sub", "idx", "sup", "smi", "sami",
];
type Error = (&'static str, &'static str);
type Result<T> = std::result::Result<T, Error>;

pub(super) async fn play(args: &Value, profile: Option<&Path>, cancel: CancellationToken) -> Value {
    let input = args.clone();
    let request = match tokio::task::spawn_blocking(move || Request::parse(&input)).await {
        Ok(Ok(request)) => request,
        Ok(Err(error)) => return failure(error),
        Err(_) => {
            return failure(("OSError", "Could not validate the selected media"));
        }
    };
    let profile = profile
        .map(Path::to_path_buf)
        .or_else(status::config_directory);
    let choice = select_player(profile.as_deref(), request.player, request.subtitles.len()).await;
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
                return failure(("OSError", "Could not create the local execution record"));
            }
        };
    let resolved = request.resolve(profile.as_deref(), &cancel).await;
    tokio::task::spawn_blocking(move || {
        let outcome = match (resolved, choice, profile) {
            (Err(value), _, _) => value,
            (_, Err(error), _) => failure(error),
            (_, Ok(None), _) => player_failure("player_unavailable",
                "Install or configure a player that supports all selected subtitles; no player was launched"),
            (Ok(media), Ok(Some(choice)), Some(profile)) => {
                if cancel.is_cancelled() { json!({"state":"cancelled"}) }
                else { launch(&request, &choice, &profile, &media, &cancel) }
            },
            _ => failure(("OSError","Could not resolve the local configuration directory")),
        };
        job.finish(outcome)
    }).await.unwrap_or_else(|_| failure(("OSError","Could not publish the player acknowledgement")))
}

fn failure((code, message): Error) -> Value {
    local_job::failure(OPERATION, code, message)
}

fn invalid(message: &'static str) -> Error {
    ("ValueError", message)
}

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
enum Player {
    Mpv,
    Mpc,
    PotPlayer,
    Vlc,
}

impl Player {
    const ORDER: [Self; 4] = [Self::Mpv, Self::Mpc, Self::PotPlayer, Self::Vlc];
    fn from_key(value: &str) -> Option<Self> {
        Self::ORDER.into_iter().find(|player| player.key() == value)
    }
    fn key(self) -> &'static str {
        match self {
            Self::Mpv => "mpv",
            Self::Mpc => "mpc",
            Self::PotPlayer => "potplayer",
            Self::Vlc => "vlc",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Mpv => "MPV",
            Self::Mpc => "MPC-HC",
            Self::PotPlayer => "PotPlayer",
            Self::Vlc => "VLC",
        }
    }
    fn single_subtitle_only(self) -> bool {
        matches!(self, Self::PotPlayer | Self::Vlc)
    }
}

enum Input {
    Media(Media),
    Stream(String),
    ProviderFile(Value),
}

#[derive(Clone)]
struct Media {
    target: String,
    network: bool,
}

struct Request {
    input: Input,
    player: Option<Player>,
    subtitles: Vec<String>,
    default_subtitle: Option<String>,
    title: Option<String>,
    allow_provider_download: bool,
    network_buffer: bool,
}

impl Request {
    fn parse(args: &Value) -> Result<Self> {
        let fields = [
            "media",
            "stream_id",
            "provider_file",
            "player",
            "subtitle_path",
            "subtitle_paths",
            "default_subtitle_path",
            "title",
            "allow_provider_download",
            "network_buffer",
        ];
        if !args
            .as_object()
            .is_some_and(|map| map.keys().all(|key| fields.contains(&key.as_str())))
        {
            return Err(invalid("Missing or unknown operation fields"));
        }
        let allow_provider_download = match args.get("allow_provider_download") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or(invalid("allow_provider_download must be boolean"))?,
        };
        let network_buffer = match args.get("network_buffer") {
            None => true,
            Some(value) => value.as_bool().ok_or(invalid("network_buffer must be boolean"))?,
        };
        let player = match args.get("player") {
            None => None,
            Some(value) if value == "auto" => None,
            Some(value) => Some(
                value
                    .as_str()
                    .and_then(Player::from_key)
                    .ok_or(invalid("Invalid player"))?,
            ),
        };
        let input = match (
            args.get("media"),
            args.get("stream_id"),
            args.get("provider_file"),
        ) {
            (Some(media), None, None) => Input::Media(Media::parse(media)?),
            (None, Some(token), None) => Input::Stream(
                token
                    .as_str()
                    .filter(|value| {
                        value.len() == 32
                            && value.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
                    })
                    .ok_or(invalid("Invalid stream_id"))?
                    .to_owned(),
            ),
            (None, None, Some(file)) => {
                if allow_provider_download {
                    return Err(invalid("provider_file requires an existing ready cloud file"));
                }
                provider_files::validate_resolution(file).map_err(invalid)?;
                Input::ProviderFile(file.clone())
            }
            _ => {
                return Err(invalid(
                    "Supply exactly one of media, stream_id or provider_file",
                ));
            }
        };
        let single = args.get("subtitle_path").filter(|value| !value.is_null());
        if single.is_some() && args.get("subtitle_paths").is_some() {
            return Err(invalid("Supply subtitle_path or subtitle_paths, not both"));
        }
        let subtitle_values = match args.get("subtitle_paths") {
            Some(value) => value
                .as_array()
                .map(Vec::as_slice)
                .filter(|paths| paths.len() <= 8)
                .ok_or(invalid(
                    "subtitle_paths must be an array of at most 8 local files",
                ))?,
            None => single.map(std::slice::from_ref).unwrap_or(&[]),
        };
        let mut seen = HashSet::new();
        let mut subtitles = Vec::new();
        for item in subtitle_values {
            let path = checked_text(
                item,
                "subtitle path must be a nonempty string without line breaks",
            )?;
            let resolved = Path::new(path)
                .canonicalize()
                .ok()
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|value| value.to_str())
                            .is_some_and(|ext| {
                                SUBTITLE_EXTENSIONS
                                    .iter()
                                    .any(|s| ext.eq_ignore_ascii_case(s))
                            })
                })
                .ok_or(invalid(
                    "Each subtitle must be an existing supported local subtitle file",
                ))?;
            let display = display_path(&resolved);
            if seen.insert(display.to_lowercase()) {
                subtitles.push(display);
            }
        }
        let default_subtitle = match args
            .get("default_subtitle_path")
            .filter(|value| !value.is_null())
        {
            Some(value) => {
                let path = checked_text(
                    value,
                    "default_subtitle_path must be a nonempty string without line breaks",
                )?;
                let path = Path::new(path)
                    .canonicalize()
                    .ok()
                    .map(|path| display_path(&path).to_lowercase());
                Some(subtitles.iter().find(|value| path.as_ref().is_some_and(|path| value.to_lowercase()==*path))
                    .ok_or(invalid("default_subtitle_path must be one of the explicitly supplied subtitle files"))?.clone())
            }
            None => subtitles.first().cloned(),
        };
        let title =
            args.get("title")
                .filter(|value| !value.is_null())
                .map(|value| {
                    checked_text(value, "title must be a nonempty string without line breaks")
                        .and_then(|title| {
                            if title.chars().count() <= 200 {
                                Ok(title.to_owned())
                            } else {
                                Err(invalid("title must be at most 200 characters"))
                            }
                        })
                })
                .transpose()?;
        Ok(Self {
            input,
            player,
            subtitles,
            default_subtitle,
            title,
            allow_provider_download,
            network_buffer,
        })
    }

    async fn resolve(
        &self,
        profile: Option<&Path>,
        cancel: &CancellationToken,
    ) -> std::result::Result<Media, Value> {
        let mut value = match &self.input {
            Input::Media(media) => return Ok(media.clone()),
            Input::Stream(token) => {
                torrentio_registry::resolve(
                    token,
                    self.allow_provider_download,
                    cancel.clone(),
                    50,
                    profile,
                )
                .await
            }
            Input::ProviderFile(file) => {
                provider_files::resolve(file.clone(), cancel.clone(), profile).await
            }
        };
        let object = value.as_object_mut().expect("resolver returns an object");
        let url = object.remove("url");
        object.remove("schema_version");
        object.remove("operation");
        if value["state"] != "ready" {
            return Err(value);
        }
        let url = url
            .as_ref()
            .and_then(Value::as_str)
            .ok_or_else(|| failure(invalid("Expected an HTTPS media URL without userinfo")))?;
        if !valid_https(url) {
            return Err(failure(invalid(
                "Expected an HTTPS media URL without userinfo",
            )));
        }
        Ok(Media {
            target: url.to_owned(),
            network: true,
        })
    }
}

fn checked_text<'a>(value: &'a Value, message: &'static str) -> Result<&'a str> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && !s.contains(['\r', '\n', '\0']))
        .ok_or(invalid(message))
}

fn valid_https(uri: &str) -> bool {
    uri.starts_with("https://")
        && !uri.bytes().any(|b| b < 32 || b == b'\\')
        && url::Url::parse(uri).is_ok_and(|url| {
            url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && !(url.host_str() == Some(torrentio_registry::HOST)
                    && url.path().starts_with("/resolve/"))
        })
}

impl Media {
    fn parse(value: &Value) -> Result<Self> {
        let value = checked_text(value, "media must be a nonempty string without line breaks")?;
        if value.starts_with("https://") {
            if !valid_https(value) {
                return Err(invalid("Expected an HTTPS media URL without userinfo"));
            }
            return Ok(Self {
                target: value.to_owned(),
                network: true,
            });
        }
        let path = Path::new(value)
            .canonicalize()
            .ok()
            .filter(|path| path.is_file())
            .ok_or(invalid("play requires an existing local file or HTTPS URL"))?;
        Ok(Self {
            target: display_path(&path),
            network: false,
        })
    }
}

struct Choice {
    player: Player,
    executable: PathBuf,
    fallback: Option<Player>,
}

async fn select_player(
    profile: Option<&Path>,
    request: Option<Player>,
    count: usize,
) -> Result<Option<Choice>> {
    let profile = profile.ok_or((
        "OSError",
        "Could not resolve the local configuration directory",
    ))?;
    let settings = read_json(&profile.join("playback.json")).await?;
    let config = read_json(&profile.join("debrid.json"))
        .await
        .unwrap_or(Value::Null);
    let preference = config["default_player"]
        .as_str()
        .unwrap_or("mpc")
        .to_ascii_lowercase();
    let preferred = match preference.as_str() {
        "mpc-hc" | "mpchc" => Some(Player::Mpc),
        "harbor" => Some(Player::Mpv),
        value => Player::from_key(value),
    };
    tokio::task::spawn_blocking(move || select_configured(&settings, request.or(preferred), count))
        .await
        .map_err(|_| ("OSError", "Could not find the requested player"))?
}

async fn read_json(path: &Path) -> Result<Value> {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
        Err(_) => return Err(("OSError", "OSError")),
    };
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| ("OSError", "OSError"))?;
    if bytes.len() > 1024 * 1024 {
        return Err(("OSError", "OSError"));
    }
    serde_json::from_slice(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes))
        .map_err(|_| ("JSONDecodeError", "JSONDecodeError"))
}

fn select_configured(
    settings: &Value,
    first: Option<Player>,
    count: usize,
) -> Result<Option<Choice>> {
    let empty = Map::new();
    let overrides = settings
        .get("player_paths")
        .map(Value::as_object)
        .unwrap_or(Some(&empty))
        .ok_or(invalid("playback.json player_paths must be an object"))?;
    let order = first
        .into_iter()
        .chain(Player::ORDER.into_iter().filter(|p| Some(*p) != first));
    for player in order {
        if count > 1 && player.single_subtitle_only() {
            continue;
        }
        if let Some(executable) = executable(player, overrides)? {
            return Ok(Some(Choice {
                player,
                executable,
                fallback: first.filter(|first| *first != player),
            }));
        }
    }
    Ok(None)
}

fn executable(player: Player, overrides: &Map<String, Value>) -> Result<Option<PathBuf>> {
    if let Some(value) = overrides.get(player.key()).filter(|value| !value.is_null()) {
        let value = checked_text(
            value,
            "Configured player executable must be a nonempty string without line breaks",
        )?;
        let file = PathBuf::from(value);
        if !file.is_absolute()
            || !file.is_file()
            || matches!(
                file.extension()
                    .and_then(|ext| ext.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("bat" | "cmd")
            )
        {
            return Err(invalid(
                "Configured player must be an existing absolute executable",
            ));
        }
        return Ok(Some(file));
    }
    let candidates: &[&str] = match player {
        Player::Mpv => &[r"C:\Program Files\mpv\mpv.exe", r"C:\mpv\mpv.exe"],
        Player::Mpc => &[
            r"C:\Program Files (x86)\K-Lite Codec Pack\MPC-HC64\mpc-hc64.exe",
            r"C:\Program Files\MPC-HC\mpc-hc64.exe",
            r"C:\Program Files (x86)\MPC-HC\mpc-hc.exe",
            r"C:\Program Files\K-Lite Codec Pack\MPC-HC64\mpc-hc64.exe",
        ],
        Player::PotPlayer => &[
            r"C:\Program Files\DAUM\PotPlayer\PotPlayerMini64.exe",
            r"C:\Program Files\DAUM\PotPlayer\PotPlayer64.exe",
            r"C:\Program Files (x86)\DAUM\PotPlayer\PotPlayer.exe",
        ],
        Player::Vlc => &[
            r"C:\Program Files\VideoLAN\VLC\vlc.exe",
            r"C:\Program Files (x86)\VideoLAN\VLC\vlc.exe",
        ],
    };
    let harbor = std::env::var_os("USERPROFILE")
        .filter(|_| player == Player::Mpv)
        .map(|home| PathBuf::from(home).join(r"AppData\Local\Harbor\mpv.exe"))
        .filter(|path| path.is_file());
    let names: &[&str] = if player == Player::Mpv {
        &["mpv.exe", "mpvnet.exe"]
    } else {
        &[]
    };
    let found = harbor
        .or_else(|| {
            candidates
                .iter()
                .map(PathBuf::from)
                .find(|path| path.is_file())
        })
        .or_else(|| {
            let primary = format!("{}.exe", player.key());
            std::iter::once(primary.as_str())
                .chain(names.iter().copied())
                .find_map(|name| {
                    std::env::split_paths(&std::env::var_os("PATH")?)
                        .map(|dir| dir.join(name))
                        .find(|file| file.is_file())
                })
        });
    Ok(found)
}

fn player_failure(code: &str, message: &str) -> Value {
    json!({"state":"failed","player":null,"completion_confirmed":false,"error":{"code":code,"message":message}})
}

fn launch(
    request: &Request,
    choice: &Choice,
    profile: &Path,
    media: &Media,
    cancel: &CancellationToken,
) -> Value {
    let Ok((mut args, playlist)) = arguments(request, choice.player, profile, media) else {
        return failure(("OSError", "OSError"));
    };
    let control = if choice.player == Player::Mpc && request.default_subtitle.is_some() {
        match mpc::Control::new() {
            Ok(control) => {
                args = vec!["/new".into()];
                Some(control)
            }
            Err(_) => return failure(("OSError", "OSError")),
        }
    } else {
        None
    };
    if cancel.is_cancelled() {
        return json!({"state":"cancelled"});
    }
    let child = match InteractiveChild::launch(&choice.executable, &args) {
        Ok(child) => child,
        Err(_) => {
            return player_failure(
                "player_launch_failed",
                "Could not start the selected player",
            );
        }
    };
    match child.wait(Duration::from_millis(150)) {
        Ok(None | Some(0)) => {}
        Ok(Some(_)) => {
            return player_failure(
                "player_exited",
                "The selected player exited unsuccessfully during launch",
            );
        }
        Err(_) => {
            return player_failure(
                "player_launch_failed",
                "Could not confirm the selected player's launch",
            );
        }
    }
    let mut default_confirmed = false;
    if let (Some(control), Some(playlist), Some(target)) = (
        control,
        playlist.as_ref(),
        request.default_subtitle.as_deref(),
    ) {
        control.arm(child.pid);
        if !control.select(
            &playlist.to_string_lossy(),
            target,
            &request.subtitles,
            cancel,
            Duration::from_secs(8),
        ) {
            let tracks = control.state();
            drop(control);
            if child.stop().is_err() {
                return player_failure(
                    "default_subtitle_unconfirmed",
                    "MPC-HC could not confirm the requested subtitle or that the new player stopped",
                );
            }
            if cancel.is_cancelled() {
                return json!({"state":"cancelled"});
            }
            if let Some(fallback) = mpv_fallback(profile, request.subtitles.len()) {
                let mut result = launch(request, &fallback, profile, media, cancel);
                result["requested_player"] =
                    json!(request.player.map(Player::key).unwrap_or("auto"));
                result["player_fallback_from"] = json!("mpc");
                result["player_fallback_reason"] = json!("default_subtitle_unconfirmed");
                return result;
            }
            let mut result = player_failure(
                "default_subtitle_unconfirmed",
                "MPC-HC could not confirm the requested subtitle; the new player was stopped",
            );
            result["error"]["available_track_names"] = json!(tracks.names);
            result["error"]["native_api_connected"] = json!(tracks.connected);
            result["error"]["native_track_state"] = json!(tracks.current);
            return result;
        }
        default_confirmed = true;
    }
    let mut result = json!({"state":"submitted","player":choice.player.label(),"completion_confirmed":false,
        "requested_player":request.player.map(Player::key).unwrap_or("auto"),"process_id":child.pid,
        "evidence_source":"player_process_started","playback_confirmed":false,"submitted_subtitle_paths":request.subtitles,
        "subtitle_count":request.subtitles.len(),"default_subtitle_path":request.default_subtitle,
        "default_subtitle_confirmed":default_confirmed,"media_kind":if media.network {"https"} else {"local_file"}});
    if choice.player == Player::Mpv && media.network {
        result["network_buffer_applied"] = json!(request.network_buffer);
    }
    if let Some(file) = playlist {
        result["playlist_file"] = json!(file);
    }
    if let Some(fallback) = choice.fallback {
        result["player_fallback_from"] = json!(fallback.key());
        result["player_fallback_reason"] = json!(if fallback.single_subtitle_only()
            && request.subtitles.len() > 1
        {
            "subtitle_selection_capability"
        } else {
            "player_unavailable"
        });
    }
    result
}

fn mpv_fallback(profile: &Path, subtitles: usize) -> Option<Choice> {
    let path = profile.join("playback.json");
    let settings = match fs::File::open(path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(1024 * 1024 + 1).read_to_end(&mut bytes).ok()?;
            if bytes.len() > 1024 * 1024 {
                return None;
            }
            serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).ok()?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(_) => return None,
    };
    select_configured(&settings, Some(Player::Mpv), subtitles)
        .ok()
        .flatten()
        .filter(|choice| choice.player == Player::Mpv)
}

fn arguments(
    request: &Request,
    player: Player,
    profile: &Path,
    media: &Media,
) -> std::io::Result<(Vec<OsString>, Option<PathBuf>)> {
    let mut playlist = None;
    let arguments = match player {
        Player::Mpv => {
            let mut args = vec!["--force-window=yes".to_owned(), "--sub-auto=no".to_owned()];
            if media.network && request.network_buffer {
                args.extend([
                    "--cache=yes",
                    "--cache-on-disk=no",
                    "--cache-pause-initial=no",
                    "--cache-secs=20",
                    "--demuxer-max-bytes=256MiB",
                    "--demuxer-max-back-bytes=64MiB",
                    "--network-timeout=15",
                    "--stream-lavf-o-append=reconnect=1,reconnect_on_network_error=1,reconnect_delay_max=3",
                ].into_iter().map(str::to_owned));
            }
            if let Some(title) = &request.title {
                args.push(format!("--title={title}"));
            }
            args.extend(
                request
                    .subtitles
                    .iter()
                    .map(|path| format!("--sub-file={path}")),
            );
            if let Some(path) = &request.default_subtitle {
                let file =
                    auxiliary_file(profile, "select-default.lua", mpv_script(path).as_bytes())?;
                args.push(format!("--script={}", file.display()));
            }
            args.extend(["--".to_owned(), media.target.clone()]);
            args
        }
        Player::Mpc => {
            let target = if request.title.is_some() || !request.subtitles.is_empty() {
                let mut content = String::from("\u{feff}MPCPLAYLIST\r\n1,type,0\r\n");
                if let Some(title) = &request.title {
                    content.push_str(&format!("1,label,{title}\r\n"));
                }
                content.push_str(&format!("1,filename,{}\r\n", media.target));
                for subtitle in &request.subtitles {
                    content.push_str(&format!("1,subtitle,{subtitle}\r\n"));
                }
                let path = auxiliary_file(profile, "selected.mpcpl", content.as_bytes())?;
                let target = path.to_string_lossy().into_owned();
                playlist = Some(path);
                target
            } else {
                media.target.clone()
            };
            vec![target, "/new".to_owned(), "/play".to_owned()]
        }
        Player::Vlc => {
            let mut args = vec![
                media.target.clone(),
                "--no-sub-autodetect-file".to_owned(),
                "--input-slave=".to_owned(),
            ];
            if let Some(path) = &request.default_subtitle {
                args.push(format!("--sub-file={path}"));
            }
            args
        }
        Player::PotPlayer => {
            let mut args = vec![media.target.clone()];
            if let Some(path) = &request.default_subtitle {
                args.push(format!("/sub={path}"));
            }
            args
        }
    };
    Ok((
        arguments.into_iter().map(OsString::from).collect(),
        playlist,
    ))
}

fn auxiliary_file(profile: &Path, name: &str, content: &[u8]) -> std::io::Result<PathBuf> {
    let parent = profile.join("torrentx-playback");
    fs::create_dir_all(&parent)?;
    let directory = parent.join(local_job::next_job_id());
    fs::create_dir(&directory)?;
    let path = directory.join(name);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?
        .write_all(content)?;
    Ok(path)
}

fn mpv_script(path: &str) -> String {
    let mut equals = String::new();
    while path.contains(&format!("]{equals}]")) {
        equals.push('=');
    }
    let literal = format!("[{equals}[{path}]{equals}]");
    const SCRIPT: &str = r#"local target = TARGET
local loaded, selected = false, false
local function normalize(path)
    path = path:gsub("\\", "/")
    if package.config:sub(1,1) == "\\" then path = path:lower() end
    return path
end
local function choose()
    if not loaded or selected then return end
    for _, track in ipairs(mp.get_property_native("track-list", {})) do
        if track.type == "sub" and track.external and track["external-filename"]
            and normalize(track["external-filename"]) == normalize(target) then
            selected = true
            mp.set_property_native("sid", track.id)
            mp.set_property_native("sub-visibility", true)
            mp.unobserve_property(choose)
            return
        end
    end
end
mp.observe_property("track-list", "native", choose)
mp.register_event("file-loaded", function() loaded = true; choose() end)
"#;
    SCRIPT.replacen("TARGET", &literal, 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("episode,chosen.mkv");
        let english = root.path().join("chosen]] English.srt");
        let arabic = root.path().join("اختيار عربي.ass");
        for path in [&media, &english, &arabic] {
            fs::write(path, b"original fixture").unwrap();
        }
        (root, media, english, arabic)
    }

    #[test]
    fn https_mpv_can_buffer_without_waiting_at_start_or_touching_local_playback() {
        let (root, local, _, _) = selected();
        for (media, buffer, expected) in [
            (json!("https://example.invalid/movie.mkv"), true, true),
            (json!("https://example.invalid/movie.mkv"), false, false),
            (json!(local), true, false),
        ] {
            let request = Request::parse(&json!({"media":media,"network_buffer":buffer})).unwrap();
            let Input::Media(media) = &request.input else { panic!("media input") };
            let (args, _) = arguments(&request, Player::Mpv, root.path(), media).unwrap();
            assert_eq!(args.iter().any(|arg| arg == "--cache-pause-initial=no"), expected);
            assert_eq!(args.last().unwrap(), media.target.as_str());
        }
    }

    #[test]
    fn provider_playback_requires_an_exact_file_and_keeps_the_chosen_default() {
        let (_root, media, english, arabic) = selected();
        let file = json!({"service":"torbox","transfer_id":"42","file_id":"2"});
        let request = Request::parse(&json!({
            "provider_file":file,"subtitle_paths":[english,arabic],
            "default_subtitle_path":arabic
        }))
        .unwrap();
        assert!(matches!(request.input, Input::ProviderFile(ref selected) if selected == &file));
        assert_eq!(request.subtitles.len(), 2);
        assert_eq!(request.default_subtitle.as_ref(), request.subtitles.get(1));

        for invalid_request in [
            json!({"provider_file":file,"media":media}),
            json!({"provider_file":file,"stream_id":"a".repeat(32)}),
            json!({"provider_file":file,"allow_provider_download":true}),
            json!({"provider_file":{"service":"torbox","transfer_id":"42"}}),
        ] {
            assert!(Request::parse(&invalid_request).is_err());
        }
    }

    #[test]
    fn mpv_keeps_all_subtitles_in_order_and_quotes_the_requested_default() {
        let (root, media, english, arabic) = selected();
        let request = Request::parse(
            &json!({"media":media,"subtitle_paths":[arabic,english,arabic],
            "default_subtitle_path":english,"title":"عنوان, مختار"}),
        )
        .unwrap();
        assert_eq!(request.subtitles.len(), 2);
        let Input::Media(media) = &request.input else {
            panic!("local media")
        };
        let (args, playlist) = arguments(&request, Player::Mpv, root.path(), media).unwrap();
        assert!(playlist.is_none());
        assert_eq!(
            args[..3]
                .iter()
                .map(|arg| arg.to_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "--force-window=yes",
                "--sub-auto=no",
                "--title=عنوان, مختار"
            ]
        );
        assert_eq!(
            args[3].to_str().unwrap(),
            format!("--sub-file={}", request.subtitles[0])
        );
        assert_eq!(
            args[4].to_str().unwrap(),
            format!("--sub-file={}", request.subtitles[1])
        );
        assert_eq!(args[6], "--");
        let script =
            fs::read_to_string(args[5].to_str().unwrap().strip_prefix("--script=").unwrap())
                .unwrap();
        assert!(script.starts_with(&format!("local target = [=[{}]=]", request.subtitles[1])));
        assert_eq!(fs::read(arabic).unwrap(), b"original fixture");
    }

    #[test]
    fn explicit_unlisted_default_and_credential_bearing_urls_are_rejected() {
        let (_root, media, english, arabic) = selected();
        // The chosen default must be listed, even when it exists locally.
        for request in [
            json!({"media":media,"subtitle_paths":[english],"default_subtitle_path":arabic}),
            json!({"media":"https://user:secret@example.invalid/asset"}),
            json!({"media":"https://torrentio.strem.fun/resolve/torbox/private"}),
        ] {
            assert!(Request::parse(&request).is_err());
        }
    }

    #[test]
    fn player_fallback_preserves_multi_subtitle_capability() {
        let root = tempfile::tempdir().unwrap();
        let fake = root.path().join("fixture.exe");
        fs::write(&fake, b"not launched").unwrap();
        let config = json!({"player_paths":{"mpv":fake}});
        let choice = select_configured(&config, Some(Player::Vlc), 2)
            .unwrap()
            .unwrap();
        assert_eq!(choice.player, Player::Mpv);
        assert_eq!(choice.fallback, Some(Player::Vlc));
        assert_eq!(choice.executable, fake);
    }
}
