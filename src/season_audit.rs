//! Inventory one user-selected season without modifying the local library.
use crate::analysis::EpisodeRange;
use crate::media::subtitles::{
    SubtitleSamplingLimits, SubtitleSource, SubtitleTracksRequest, list_tracks,
};
use crate::media::{MediaInput, MediaInspectionLimits, MediaInspectionRequest, inspect_media};
use crate::subtitle_diagnostics::{is_arabic_script, read_subtitle, visible_text};
use crate::torrent::{TorrentRuntime, coverage::local_episode_numbers, media_kind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const MAX_ENTRIES: usize = 4096;
const MAX_DEPTH: usize = 8;
const MAX_EPISODES: u16 = 200;
const MAX_FILES: usize = 256;
const MAX_PROBES: usize = 128;
const MAX_SIDECARS: usize = 8;
const MAX_DETAILS: usize = 30;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    directory: PathBuf,
    season: u16,
    episodes: EpisodeRange,
    #[serde(default = "include_subfolders")]
    recursive: bool,
    #[serde(default = "default_probe_limit")]
    probe_limit: usize,
}

fn include_subfolders() -> bool {
    true
}
fn default_probe_limit() -> usize {
    48
}

#[derive(Clone, Debug)]
struct Video {
    path: PathBuf,
    episode_numbers: Vec<u16>,
    declared_season: Option<u16>,
    sidecars: Vec<Sidecar>,
    omitted_sidecars: usize,
}

#[derive(Debug, Clone)]
struct Sidecar {
    path: PathBuf,
    language_label: Option<String>,
    restricted: bool,
}

pub(crate) fn valid_directory(path: &Path) -> bool {
    let path_text = path.to_string_lossy();
    path.is_absolute()
        && path_text.len() <= 4096
        && !path_text.contains("://")
        && !path_text
            .as_bytes()
            .get(..2)
            .is_some_and(|prefix| prefix.iter().all(|&byte| matches!(byte, b'/' | b'\\')))
}

fn validate(request: &Request) -> Result<(), String> {
    if !valid_directory(&request.directory) {
        return Err("directory must be an absolute local path".into());
    }
    if request.season > 99
        || request.episodes.start > request.episodes.end
        || request.episodes.end > 9999
        || request.episodes.end - request.episodes.start >= MAX_EPISODES
    {
        return Err(
            "Use season 0..99 and an explicit ascending range of up to 200 episodes within 0..9999"
                .into(),
        );
    }
    if request.probe_limit > MAX_PROBES {
        return Err("probe_limit must be within 0..128".into());
    }
    Ok(())
}

pub(crate) fn is_link(metadata: &fs::Metadata) -> bool {
    if metadata.is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    false
}

pub(crate) fn path_within_root(root: &Path) -> Result<(), String> {
    for ancestor in root.ancestors() {
        let metadata = fs::symlink_metadata(ancestor)
            .map_err(|error| format!("Cannot open season directory: {error}"))?;
        if !metadata.is_dir() || is_link(&metadata) {
            return Err("Choose a regular directory without symlinks or junctions".into());
        }
    }
    Ok(())
}

fn tokens(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

fn extra_path(path: &Path) -> bool {
    static EXTRAS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)^(?:n?cop|n?ced|pv|trailer|preview|sample|teaser|creditless)(?:[0-9]+)?$",
        )
        .unwrap()
    });
    let stem = path.file_stem().and_then(|v| v.to_str()).unwrap_or("");
    path.parent().into_iter().flat_map(Path::iter).any(|part| {
        matches!(
            part.to_string_lossy().to_ascii_lowercase().as_str(),
            "sample" | "samples" | "extras" | "trailers" | "featurettes"
        )
    }) || tokens(stem).any(|word| EXTRAS.is_match(word))
}

fn restricted_title(value: &str) -> bool {
    tokens(value).any(|word| {
        matches!(
            word.to_ascii_lowercase().as_str(),
            "forced" | "sign" | "signs" | "song" | "songs" | "karaoke" | "commentary"
        )
    })
}

fn arabic_label(value: &str) -> bool {
    value.eq_ignore_ascii_case("ar")
        || value.eq_ignore_ascii_case("ara")
        || value.eq_ignore_ascii_case("arabic")
        || matches!(value, "عربي" | "العربية")
        || value.split_once('-').is_some_and(|(primary, suffix)| {
            (primary.eq_ignore_ascii_case("ar") || primary.eq_ignore_ascii_case("ara"))
                && suffix.split('-').all(|tag| {
                    (2..=8).contains(&tag.len()) && tag.bytes().all(|c| c.is_ascii_alphanumeric())
                })
        })
}

fn subtitle_suffixes(suffixes: &[&str]) -> Option<Option<String>> {
    let mut language = None;
    for part in suffixes {
        if matches!(
            *part,
            "forced" | "sign" | "signs" | "song" | "songs" | "sdh" | "hi" | "cc" | "default" | "full"
        ) {
            continue;
        }
        let primary = part.split('-').next().unwrap_or("");
        if language.is_some()
            || (!arabic_label(part)
                && !matches!(*part, "und" | "unknown")
                && crate::media::normalize_language(primary).is_none())
        {
            return None;
        }
        language = Some((*part).to_string());
    }
    Some(language)
}

// A sidecar belongs to the video stem in the same directory, with optional
// dot-separated language and disposition suffixes. Never match on episode alone.
fn sidecar_for(path: &Path, video: &Path, exact_video_subfolder: bool) -> Option<Sidecar> {
    let stem = path.file_stem()?.to_str()?.to_lowercase();
    let video_stem = video.file_stem()?.to_str()?.to_lowercase();
    let suffix = if exact_video_subfolder {
        stem.as_str()
    } else {
        let suffix = stem.strip_prefix(&video_stem)?;
        if suffix.is_empty() {
            ""
        } else {
            suffix.strip_prefix('.')?
        }
    };
    let parts: Vec<_> = suffix.split('.').filter(|part| !part.is_empty()).collect();
    Some(Sidecar {
        path: path.to_owned(),
        language_label: if exact_video_subfolder {
            subtitle_suffixes(&parts).flatten()
        } else {
            subtitle_suffixes(&parts)?
        },
        restricted: restricted_title(suffix),
    })
}

fn is_subtitle_folder(path: &Path) -> bool {
    path.file_name()
        .and_then(|part| part.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("subs") || name.eq_ignore_ascii_case("subtitles")
        })
}

fn matching_sidecars(video: &Path, groups: &BTreeMap<PathBuf, Vec<PathBuf>>) -> Vec<Sidecar> {
    let mut matched = Vec::new();
    let Some(parent) = video.parent() else {
        return matched;
    };
    let video_stem = video
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_lowercase();
    for (directory, paths) in groups {
        let beside = directory == parent;
        let subtitle_folder = is_subtitle_folder(directory) && directory.parent() == Some(parent);
        let episode_folder = directory
            .parent()
            .is_some_and(|subs| is_subtitle_folder(subs) && subs.parent() == Some(parent))
            && directory
                .file_name()
                .and_then(|part| part.to_str())
                .is_some_and(|name| name.to_lowercase() == video_stem);
        if beside || subtitle_folder || episode_folder {
            matched.extend(
                paths
                    .iter()
                    .filter_map(|path| sidecar_for(path, video, episode_folder)),
            );
        }
    }
    matched
}

#[derive(Default)]
struct Inventory {
    videos: Vec<Video>,
    unnumbered_files: Vec<PathBuf>,
    other_season_files: usize,
    outside_range_files: usize,
    extras_skipped: usize,
    empty_videos_skipped: usize,
    links_skipped: usize,
    entries: usize,
}

impl Inventory {
    fn discover(request: &Request, cancel: &CancellationToken) -> Result<Self, String> {
        path_within_root(&request.directory)?;
        let mut inventory = Self::default();
        let mut pending = vec![(request.directory.clone(), 0)];
        let mut sidecars: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
        while let Some((directory, depth)) = pending.pop() {
            let entries = fs::read_dir(&directory)
                .map_err(|error| format!("Cannot read season folder: {error}"))?;
            for entry in entries {
                if cancel.is_cancelled() {
                    return Err("Season audit cancelled".into());
                }
                inventory.entries += 1;
                if inventory.entries > MAX_ENTRIES {
                    return Err(
                        "Season directory exceeds 4096 entries. Select a smaller folder".into(),
                    );
                }
                let path = entry.map_err(|error| error.to_string())?.path();
                let metadata = fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
                if is_link(&metadata) {
                    inventory.links_skipped += 1;
                    continue;
                }
                if metadata.is_dir() {
                    if request.recursive {
                        if depth >= MAX_DEPTH {
                            return Err(
                                "Season directory exceeds 8 nested levels. Select a smaller folder"
                                    .into(),
                            );
                        }
                        pending.push((path, depth + 1));
                    }
                    continue;
                }
                if !metadata.is_file() {
                    continue;
                }
                let relative = path
                    .strip_prefix(&request.directory)
                    .expect("directory entry is under the requested root");
                let name = relative.to_string_lossy().replace('\\', "/");
                match media_kind(&name) {
                    "subtitle" => {
                        sidecars.entry(directory.clone()).or_default().push(path);
                    }
                    "video" if extra_path(relative) => inventory.extras_skipped += 1,
                    "video" if metadata.len() == 0 => inventory.empty_videos_skipped += 1,
                    "video" => {
                        let (declared_season, declared_episodes) = local_episode_numbers(&name);
                        if declared_season.is_some_and(|n| n != request.season) {
                            inventory.other_season_files += 1;
                        } else if let Some((first, last)) = declared_episodes {
                            let start = first.max(request.episodes.start);
                            let end = last.min(request.episodes.end);
                            if start > end {
                                inventory.outside_range_files += 1;
                            } else {
                                if inventory.videos.len() >= MAX_FILES {
                                    return Err("More than 256 matching video files. Narrow the expected episode range".into());
                                }
                                inventory.videos.push(Video {
                                    path,
                                    episode_numbers: (start..=end).collect(),
                                    declared_season,
                                    sidecars: vec![],
                                    omitted_sidecars: 0,
                                });
                            }
                        } else {
                            inventory.unnumbered_files.push(path);
                        }
                    }
                    _ => {}
                }
            }
        }
        inventory.videos.sort_by(|a, b| {
            a.episode_numbers[0]
                .cmp(&b.episode_numbers[0])
                .then(a.path.cmp(&b.path))
        });
        inventory.unnumbered_files.sort();
        for video in &mut inventory.videos {
            let mut matched = matching_sidecars(&video.path, &sidecars);
            matched.sort_by(|a, b| {
                b.language_label
                    .as_deref()
                    .is_some_and(arabic_label)
                    .cmp(&a.language_label.as_deref().is_some_and(arabic_label))
                    .then(a.restricted.cmp(&b.restricted))
                    .then(a.path.cmp(&b.path))
            });
            video.omitted_sidecars = matched.len().saturating_sub(MAX_SIDECARS);
            matched.truncate(MAX_SIDECARS);
            video.sidecars = matched;
        }
        Ok(inventory)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ArabicSubtitle {
    Present,
    LimitedOnly,
    Missing,
    Unknown,
}

#[derive(Default)]
struct SubtitleEvidence {
    arabic: bool,
    limited: bool,
    unknown: bool,
}

impl SubtitleEvidence {
    fn status(&self) -> ArabicSubtitle {
        if self.arabic {
            ArabicSubtitle::Present
        } else if self.unknown {
            ArabicSubtitle::Unknown
        } else if self.limited {
            ArabicSubtitle::LimitedOnly
        } else {
            ArabicSubtitle::Missing
        }
    }

    fn record(&mut self, evidence: ArabicSubtitle) {
        match evidence {
            ArabicSubtitle::Present => self.arabic = true,
            ArabicSubtitle::LimitedOnly => self.limited = true,
            ArabicSubtitle::Unknown => self.unknown = true,
            ArabicSubtitle::Missing => {}
        }
    }
}

fn embedded_status(language: Option<&str>, limited: bool) -> ArabicSubtitle {
    match language {
        Some(language) if arabic_label(language) => {
            if limited {
                ArabicSubtitle::LimitedOnly
            } else {
                ArabicSubtitle::Present
            }
        }
        Some(language)
            if crate::media::normalize_language(language).is_some()
                || language.split_once('-').is_some_and(|(primary, _)| {
                    crate::media::normalize_language(primary).is_some()
                }) =>
        {
            ArabicSubtitle::Missing
        }
        _ => ArabicSubtitle::Unknown,
    }
}

fn read_sidecar(sidecar: &Sidecar) -> (ArabicSubtitle, &'static str) {
    let arabic = sidecar.language_label.as_deref().is_some_and(arabic_label);
    let Ok(subtitle) = read_subtitle(&sidecar.path) else {
        return (ArabicSubtitle::Unknown, "unreadable_or_unsupported");
    };
    if subtitle.cues.is_empty() {
        return (ArabicSubtitle::Unknown, "no_readable_cues");
    }
    let has_arabic_script = subtitle
        .cues
        .iter()
        .any(|cue| visible_text(&cue.text).chars().any(is_arabic_script));
    match (arabic, has_arabic_script) {
        (true, true) if sidecar.restricted => (
            ArabicSubtitle::LimitedOnly,
            "arabic_label_and_script_limited",
        ),
        (true, true) => (ArabicSubtitle::Present, "arabic_label_and_script"),
        (false, true) => (
            ArabicSubtitle::Unknown,
            "arabic_script_without_matching_language_label",
        ),
        (true, false) => (
            ArabicSubtitle::Unknown,
            "arabic_label_without_arabic_script",
        ),
        (false, false) => (ArabicSubtitle::Missing, "no_arabic_script_detected"),
    }
}

async fn probe_video(
    video: &Video,
    ffprobe: &Path,
    runtime: &TorrentRuntime,
    cancel: CancellationToken,
) -> (bool, &'static str, Vec<Value>) {
    let input = MediaInput::LocalFile {
        path: video.path.clone(),
    };
    let matroska = video
        .path
        .extension()
        .and_then(|part| part.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv") || ext.eq_ignore_ascii_case("webm"));
    if matroska {
        let request = SubtitleTracksRequest {
            source: SubtitleSource::Media { input },
            limits: SubtitleSamplingLimits {
                timeout_seconds: 5,
                max_read_bytes: 2 * 1024 * 1024,
            },
        };
        let result = Box::pin(list_tracks(request, runtime, None, cancel)).await;
        let Ok(result) = result else {
            return (false, "matroska_track_headers", vec![]);
        };
        let Some(tracks) = result["tracks"].as_array() else {
            return (false, "matroska_track_headers", vec![]);
        };
        let values = tracks.iter().map(|track| {
            let language = track["language_tag"].as_str();
            let forced = track["dispositions"].as_array().is_some_and(|flags|
                flags.iter().any(|f| f == "forced" || f == "comment"));
            let limited = forced || track["title"].as_str().is_some_and(restricted_title);
            json!({"index":track["index"],"language_tag":language,"title":track["title"],"limited":limited,
                   "arabic_subtitle":embedded_status(language,limited)})
        }).collect();
        (
            result["state"] == "completed",
            "matroska_track_headers",
            values,
        )
    } else {
        let request = MediaInspectionRequest {
            input,
            limits: MediaInspectionLimits {
                timeout_seconds: 5,
                max_read_bytes: 4 * 1024 * 1024,
            },
            selection: Default::default(),
        };
        let outcome = Box::pin(inspect_media(request, ffprobe, cancel)).await;
        let Ok(outcome) = outcome else {
            return (false, "ffprobe_bounded", vec![]);
        };
        let Some(report) = outcome.report else {
            return (false, "ffprobe_bounded", vec![]);
        };
        let values = report.streams.iter().filter(|track| track.kind=="subtitle").map(|track| {
            let language = track.tags.iter().find(|(tag,_)| tag.eq_ignore_ascii_case("language")).map(|(_,value)|value.as_str());
            let limited = ["forced","comment"].iter().any(|key|track.dispositions.get(*key)==Some(&true))
                || track.title.as_deref().is_some_and(restricted_title);
            json!({"index":track.index,"language_tag":language,"title":track.title,"limited":limited,
                   "arabic_subtitle":embedded_status(language,limited)})
        }).collect();
        (
            outcome.failure_code.is_none()
                && report.streams.iter().any(|track| track.kind == "video"),
            "ffprobe_bounded",
            values,
        )
    }
}

struct VideoAudit {
    report: Value,
    status: ArabicSubtitle,
}

async fn audit_video(
    video: &Video,
    probe: bool,
    ffprobe: &Path,
    runtime: &TorrentRuntime,
    cancel: CancellationToken,
) -> VideoAudit {
    let (embedded_checked, method, mut embedded_tracks) = if probe && !cancel.is_cancelled() {
        Box::pin(probe_video(video, ffprobe, runtime, cancel.clone())).await
    } else {
        (false, "not_probed", vec![])
    };
    let mut evidence = SubtitleEvidence {
        unknown: !embedded_checked || video.omitted_sidecars > 0,
        ..Default::default()
    };
    for track in &embedded_tracks {
        // A partial container probe does not provide reliable absence, but
        // clearly tagged tracks it did discover may still be reported.
        match track["arabic_subtitle"].as_str() {
            Some("present") => evidence.record(ArabicSubtitle::Present),
            Some("limited_only") => evidence.record(ArabicSubtitle::LimitedOnly),
            Some("missing") => {}
            _ => evidence.record(ArabicSubtitle::Unknown),
        }
    }
    let mut sidecars = Vec::new();
    if !video.sidecars.is_empty() && !cancel.is_cancelled() {
        let paths = video.sidecars.clone();
        let sidecar_cancel = cancel.clone();
        match tokio::task::spawn_blocking(move || {
            paths
                .into_iter()
                .take_while(|_| !sidecar_cancel.is_cancelled())
                .map(|sidecar| {
                    let result = read_sidecar(&sidecar);
                    (sidecar, result)
                })
                .collect::<Vec<_>>()
        })
        .await
        {
            Ok(rows) => {
                for (sidecar, (status, basis)) in rows {
                    evidence.record(status);
                    sidecars.push(json!({"path":sidecar.path,"language_label":sidecar.language_label,"status":status,"basis":basis}));
                }
            }
            Err(_) => evidence.unknown = true,
        }
    }
    let status = evidence.status();
    let embedded_track_count = embedded_tracks.len();
    embedded_tracks.sort_by_key(|track| match track["arabic_subtitle"].as_str() {
        Some("present") => 0,
        Some("limited_only") => 1,
        Some("unknown") => 2,
        _ => 3,
    });
    embedded_tracks.truncate(16);
    for track in &mut embedded_tracks {
        if let Some(title) = track["title"].as_str() {
            track["title"] = json!(title.chars().take(120).collect::<String>());
        }
    }
    VideoAudit {
        status,
        report: json!({
            "path":video.path,"declared_season":video.declared_season,"episodes":video.episode_numbers,
            "arabic_subtitle":status,"embedded_probe":method,"embedded_probe_complete":embedded_checked,
            "embedded_tracks":embedded_tracks,"embedded_track_count":embedded_track_count,
            "sidecars":sidecars,"sidecars_omitted":video.omitted_sidecars,
        }),
    }
}

fn episode_report(request: &Request, inventory: &Inventory, audited: &[VideoAudit]) -> Value {
    let mut missing = Vec::new();
    let mut unresolved = Vec::new();
    let mut duplicates = Vec::new();
    let mut arabic_missing = Vec::new();
    let mut arabic_limited = Vec::new();
    let mut arabic_unknown = Vec::new();
    let mut present = Vec::new();
    let mut rows = Vec::new();
    for episode in request.episodes.start..=request.episodes.end {
        let files: Vec<_> = inventory
            .videos
            .iter()
            .enumerate()
            .filter_map(|(id, video)| video.episode_numbers.contains(&episode).then_some(id))
            .collect();
        if files.is_empty() {
            if inventory.unnumbered_files.is_empty() && inventory.links_skipped == 0 {
                missing.push(episode);
            } else {
                unresolved.push(episode);
            }
            continue;
        }
        present.push(episode);
        if files.len() > 1 {
            duplicates.push(episode);
        }
        let mut evidence = SubtitleEvidence::default();
        for &id in &files {
            evidence.record(audited[id].status);
        }
        let status = evidence.status();
        match status {
            ArabicSubtitle::Present => {}
            ArabicSubtitle::Missing => arabic_missing.push(episode),
            ArabicSubtitle::LimitedOnly => arabic_limited.push(episode),
            ArabicSubtitle::Unknown => arabic_unknown.push(episode),
        }
        rows.push(json!({"episode":episode,"file_ids":files,"arabic_subtitle":status}));
    }
    json!({"present_episodes":present,"missing_episodes":missing,"unresolved_episodes":unresolved,
        "duplicate_episodes":duplicates,"arabic_missing_episodes":arabic_missing,
        "arabic_limited_only_episodes":arabic_limited,"arabic_unknown_episodes":arabic_unknown,"episodes":rows})
}

async fn run(
    request: Request,
    ffprobe: &Path,
    runtime: &TorrentRuntime,
    cancel: CancellationToken,
) -> Result<Value, String> {
    validate(&request)?;
    let started = Instant::now();
    let directory = request.directory.clone();
    let discovery = Request {
        directory: directory.clone(),
        season: request.season,
        episodes: request.episodes,
        recursive: request.recursive,
        probe_limit: request.probe_limit,
    };
    let discover_cancel = cancel.clone();
    let inventory =
        tokio::task::spawn_blocking(move || Inventory::discover(&discovery, &discover_cancel))
            .await
            .map_err(|_| "Season directory worker failed")??;
    let probe_count = inventory.videos.len().min(request.probe_limit);
    let mut candidates = inventory.videos.iter().cloned().enumerate();
    let mut tasks = tokio::task::JoinSet::new();
    let mut audited = Vec::with_capacity(inventory.videos.len());
    loop {
        while tasks.len() < 4 && !cancel.is_cancelled() {
            let Some((index, video)) = candidates.next() else {
                break;
            };
            let (ffprobe, runtime, cancel) = (ffprobe.to_owned(), runtime.clone(), cancel.clone());
            tasks.spawn(async move {
                let audit = Box::pin(audit_video(
                    &video,
                    index < probe_count,
                    &ffprobe,
                    &runtime,
                    cancel,
                ))
                .await;
                (index, audit)
            });
        }
        let Some(audit) = tasks.join_next().await else {
            break;
        };
        audited.push(audit.map_err(|_| "Season video worker failed")?);
    }
    if cancel.is_cancelled() {
        return Err("Season audit cancelled".into());
    }
    audited.sort_by_key(|(index, _)| *index);
    let audited: Vec<_> = audited.into_iter().map(|(_, audit)| audit).collect();
    let episodes = episode_report(&request, &inventory, &audited);
    let files: Vec<_> = audited
        .into_iter()
        .enumerate()
        .map(|(id, audit)| {
            let mut report = audit.report;
            report["file_id"] = json!(id);
            report
        })
        .collect();
    Ok(
        json!({"schema_version":1,"state":"completed","directory":directory,"season":request.season,
        "expected_episodes":request.episodes,"episode_mapping_basis":"file_names",
        "coverage":episodes,"files":files,"scan":{
            "entries":inventory.entries,"recursive":request.recursive,"embedded_probe_attempts":probe_count,
            "unnumbered_files_count":inventory.unnumbered_files.len(),
            "unnumbered_files":&inventory.unnumbered_files[..inventory.unnumbered_files.len().min(MAX_DETAILS)],
            "other_season_files":inventory.other_season_files,"outside_range_files":inventory.outside_range_files,
            "extras_skipped":inventory.extras_skipped,"links_skipped":inventory.links_skipped,
            "empty_videos_skipped":inventory.empty_videos_skipped,
        },"elapsed_ms":started.elapsed().as_millis(),"selection_owner":"agent","files_modified":false,
        "limitations":[
            "File names identify episodes. Numbering and multi-episode boundaries can require manual confirmation.",
            "Arabic embedded language uses container tags. Sidecars match local file stems and use filename labels plus script evidence.",
            "Limited tracks may contain only signs or forced lines. Timing, dialogue coverage, language and translation quality are not independently verified.",
            "An episode with multiple files has Arabic evidence if any one version has it. Check the specific file before playback."
        ]}),
    )
}

pub(crate) async fn call(
    args: Value,
    ffprobe: &Path,
    runtime: &TorrentRuntime,
    cancel: CancellationToken,
) -> Value {
    let input = match serde_json::from_value(args) {
        Ok(input) => input,
        Err(error) => return crate::progressive_search::failure(error),
    };
    match Box::pin(run(input, ffprobe, runtime, cancel)).await {
        Ok(value) => value,
        Err(error) => crate::progressive_search::failure(error),
    }
}

pub(crate) fn schema() -> Value {
    json!({"type":"object","properties":{
        "directory":{"type":"string","description":"Absolute path of the user's local season directory."},
        "season":{"type":"integer","minimum":0,"maximum":99},
        "episodes":{"type":"object","properties":{"start":{"type":"integer","minimum":0,"maximum":9999},"end":{"type":"integer","minimum":0,"maximum":9999}},
            "required":["start","end"],"additionalProperties":false},
        "recursive":{"type":"boolean","default":true},
        "probe_limit":{"type":"integer","minimum":0,"maximum":MAX_PROBES,"default":default_probe_limit(),
            "description":"Max video files to open for embedded subtitle metadata. Zero still matches and reads local sidecars."}
    },"required":["directory","season","episodes"],"additionalProperties":false})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(directory: &Path) -> Request {
        Request {
            directory: directory.to_owned(),
            season: 2,
            episodes: EpisodeRange { start: 0, end: 5 },
            recursive: true,
            probe_limit: 0,
        }
    }

    #[test]
    fn inventory_counts_zero_range_and_duplicates_with_unresolved_separate() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        fs::create_dir(root.join("Season 2")).unwrap();
        for name in [
            "Story_S02E00.mkv",
            "Story S02E01-E02.mkv",
            "Story S02E01 [Alt].mkv",
            "Story S01E03.mkv",
            "Story S02E03 sample.mkv",
            "Season 2/04.mkv",
            "Unknown.mkv",
        ] {
            fs::write(root.join(name), b"local fixture").unwrap();
        }
        fs::write(root.join("Story S02E05.mkv"), b"").unwrap();
        let request = request(root);
        let inventory = Inventory::discover(&request, &CancellationToken::new()).unwrap();
        assert_eq!(inventory.extras_skipped, 1);
        assert_eq!(inventory.empty_videos_skipped, 1);
        assert_eq!(inventory.other_season_files, 1);
        assert_eq!(inventory.unnumbered_files.len(), 1);
        let audited: Vec<_> = inventory
            .videos
            .iter()
            .map(|video| VideoAudit {
                status: if video.path.to_string_lossy().contains("[Alt]") {
                    ArabicSubtitle::Present
                } else {
                    ArabicSubtitle::Missing
                },
                report: Value::Null,
            })
            .collect();
        let report = episode_report(&request, &inventory, &audited);
        assert_eq!(report["present_episodes"], json!([0, 1, 2, 4]));
        assert_eq!(report["duplicate_episodes"], json!([1]));
        assert_eq!(report["unresolved_episodes"], json!([3, 5]));
        assert_eq!(report["missing_episodes"], json!([]));
        assert_eq!(report["arabic_missing_episodes"], json!([0, 2, 4]));
    }

    #[test]
    fn sidecars_require_exact_release_and_readable_arabic_evidence() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let video = root.join("Title.S02E01.mkv");
        let good = root.join("Title.S02E01.ar-SA.srt");
        let forced = root.join("Title.S02E01.ara.forced.srt");
        let unlabeled = root.join("Title.S02E01.srt");
        let mismatch = root.join("Title.S02E01.ar.srt");
        for path in [&good, &forced, &unlabeled] {
            fs::write(path, "1\n00:00:01,000 --> 00:00:02,000\nمرحبًا\n").unwrap();
        }
        fs::write(&mismatch, b"1\n00:00:01,000 --> 00:00:02,000\nHello\n").unwrap();
        for (path, status) in [
            (good, ArabicSubtitle::Present),
            (forced, ArabicSubtitle::LimitedOnly),
            (unlabeled, ArabicSubtitle::Unknown),
            (mismatch, ArabicSubtitle::Unknown),
        ] {
            let before = fs::read(&path).unwrap();
            assert_eq!(
                read_sidecar(&sidecar_for(&path, &video, false).unwrap()).0,
                status
            );
            assert_eq!(fs::read(&path).unwrap(), before);
        }
        for wrong in [
            "Title.S02E010.ar.srt",
            "Title.S02E01.REMUX.ar.srt",
            "Title.S02E01.ar.Other.srt",
        ] {
            assert!(sidecar_for(&root.join(wrong), &video, false).is_none());
        }
    }

    #[test]
    fn unknown_paths_and_invalid_ranges_reject_before_scanning() {
        for path in [Path::new("relative"), Path::new("//example.invalid/season")] {
            assert!(validate(&request(path)).is_err());
        }
        let folder = tempfile::tempdir().unwrap();
        let mut input = request(folder.path());
        input.episodes = EpisodeRange { start: 1, end: 201 };
        assert!(validate(&input).is_err());
    }

    #[test]
    fn sidecars_recognize_arabic_script_and_region_tags() {
        let video = Path::new("Title.S02E01.mkv");
        let good = sidecar_for(Path::new("Title.S02E01.ara-Arab-SA.srt"), video, false).unwrap();
        assert!(arabic_label(good.language_label.as_deref().unwrap()));
        assert!(!arabic_label("ar--SA"));
    }

    #[test]
    fn singular_sign_and_song_names_are_limited_sidecars() {
        let video = Path::new("Title.S02E01.mkv");
        for suffix in ["sign", "song"] {
            let path = format!("Title.S02E01.ar.{suffix}.srt");
            assert!(sidecar_for(Path::new(&path), video, false).unwrap().restricted);
        }
    }

    #[test]
    fn full_arabic_sidecar_survives_the_limit_when_earlier_files_are_forced() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        fs::write(root.join("Title.S02E01.mkv"), b"fixture").unwrap();
        for tag in ["ar-AA", "ar-AB", "ar-AC", "ar-AD", "ar-AE", "ar-AF", "ar-AG", "ar-AH"] {
            fs::write(root.join(format!("Title.S02E01.{tag}.forced.srt")), b"fixture").unwrap();
        }
        fs::write(root.join("Title.S02E01.ar-ZZ.srt"), b"fixture").unwrap();
        let inventory = Inventory::discover(&request(root), &CancellationToken::new()).unwrap();
        let video = &inventory.videos[0];
        assert_eq!(video.omitted_sidecars, 1);
        assert!(!video.sidecars[0].restricted);
    }
}
