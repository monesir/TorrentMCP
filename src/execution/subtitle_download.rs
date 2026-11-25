//! Fetch only the selected external subtitle and keep its original bytes.
use super::{
    local_job::{self, Job},
    status,
    subtitle_search::providers,
};
use percent_encoding::percent_decode_str;
use regex::{Regex, bytes::Regex as ByteRegex};
use reqwest::{Client, Url, header::LOCATION};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{Cursor, Read, Write},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use zip::ZipArchive;

const OPERATION: &str = "subtitle_download";
const LIMIT: usize = 8 * 1024 * 1024;
const SUBSOURCE: &str = "api.subsource.net";
const SUBSCENE: &str = "sub-scene.com";
const DOWNLOAD_ERROR: (&str, &str) = ("URLError", "URLError");
const HTTP_ERROR: (&str, &str) = ("HTTPError", "HTTPError");
const BAD_ZIP: (&str, &str) = ("BadZipFile", "BadZipFile");
type DownloadError = (&'static str, &'static str);
type Result<T> = std::result::Result<T, DownloadError>;

static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .build()
        .ok()
});

fn invalid(message: &'static str) -> DownloadError {
    ("ValueError", message)
}

fn failure((code, message): DownloadError) -> Value {
    local_job::failure(OPERATION, code, message)
}

pub(super) async fn download(
    arguments: Value,
    profile: Option<&Path>,
    cancel: CancellationToken,
) -> Value {
    let request = match Request::parse(&arguments) {
        Ok(request) => request,
        Err(error) => return failure(error),
    };
    let profile = profile
        .map(Path::to_path_buf)
        .or_else(status::config_directory);
    let job_profile = profile.clone();
    let cancelled = || json!({"state":"cancelled"});
    if cancel.is_cancelled() {
        return cancelled();
    }
    let job =
        match tokio::task::spawn_blocking(move || Job::start(OPERATION, job_profile.as_deref()))
            .await
        {
            Ok(Ok(job)) => job,
            Ok(Err(error)) => return error,
            Err(_) => return failure(("OSError", "Could not create the local execution record")),
        };

    let payload = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(cancelled()),
        result = tokio::time::timeout(Duration::from_secs(120), request.fetch_selected(profile.as_deref())) =>
            match result {
                Ok(Ok(payload)) => Ok(payload),
                Ok(Err(error)) => Err(failure(error)),
                Err(_) => Err(json!({"state":"executor_timeout","side_effects_unknown":false})),
            }
    };
    let output_dir = PathBuf::from(request.output_dir);
    let basename = request.basename.map(safe_filename);
    let member = request.archive_member.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let result = match payload {
            Ok((name, bytes)) if !cancel.is_cancelled() => save_subtitle(
                name,
                bytes,
                &output_dir,
                basename.as_deref(),
                member.as_deref(),
                &cancel,
            )
            .unwrap_or_else(failure),
            Ok(_) => cancelled(),
            Err(error) => error,
        };
        job.finish(result)
    })
    .await
    .unwrap_or_else(|_| failure(("OSError", "Local subtitle worker failed")))
}

struct Request<'a> {
    subtitle: &'a Value,
    provider: &'a str,
    output_dir: &'a str,
    basename: Option<&'a str>,
    archive_member: Option<&'a str>,
}

impl<'a> Request<'a> {
    fn parse(value: &'a Value) -> Result<Self> {
        let fields = [
            "subtitle",
            "output_dir",
            "basename",
            "archive_member",
            "operation",
            "schema_version",
        ];
        if !value.as_object().is_some_and(|args| {
            args.contains_key("subtitle")
                && args.contains_key("output_dir")
                && args.keys().all(|key| fields.contains(&key.as_str()))
        }) {
            return Err(invalid("Missing or unknown operation fields"));
        }
        let output_dir = value["output_dir"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or(invalid("output_dir must be a nonempty string"))?;
        let subtitle = &value["subtitle"];
        let provider = subtitle["provider"]
            .as_str()
            .filter(|p| ["subdl", "subsource", "subscene", "stremio_opensubtitles"].contains(p))
            .ok_or(invalid(
                "Supply one selected subtitle record from subtitle_search",
            ))?;
        let basename = value
            .get("basename")
            .filter(|v| !v.is_null())
            .map(|v| {
                v.as_str()
                    .filter(|text| !text.trim().is_empty())
                    .ok_or(invalid("Invalid basename"))
            })
            .transpose()?;
        let archive_member = value
            .get("archive_member")
            .map(|v| {
                v.as_str()
                    .filter(|text| !text.is_empty())
                    .ok_or(invalid("Invalid archive_member"))
            })
            .transpose()?;
        Ok(Self {
            subtitle,
            provider,
            output_dir,
            basename,
            archive_member,
        })
    }

    async fn fetch_selected(&self, profile: Option<&Path>) -> Result<(String, Vec<u8>)> {
        let config;
        let mut credential = None;
        if self.provider == "subsource" {
            config = providers::configuration(profile).await;
            let key = &config["services"]["subsource"]["api_key"];
            if !key.is_null() && key.as_str() != Some("") {
                credential = Some(
                    key.as_str()
                        .filter(|key| !key.bytes().any(|byte| byte < 32))
                        .ok_or(invalid("Invalid local subtitle credential"))?,
                );
            }
        }
        let link = self.subtitle["download_url"].as_str();
        let url = if let Some(link) = link.filter(|s| !s.is_empty()) {
            https_link(link)?
        } else if self.provider == "subscene" {
            let page = self.subtitle["page_url"]
                .as_str()
                .ok_or(invalid("Choose an HTTPS subtitle download URL"))?;
            let url = https_link(page)?;
            if url.host_str() != Some(SUBSCENE) || url.port_or_known_default() != Some(443) {
                return Err(invalid("Choose a page URL from Sub-Scene"));
            }
            let body = fetch(url, None, Some(SUBSCENE)).await?;
            subscene_download_link(&body).ok_or(invalid("Selected subtitle has no download URL"))?
        } else {
            return Err(invalid("Selected subtitle has no download URL"));
        };
        let filename = percent_decode_str(url.path())
            .decode_utf8_lossy()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .to_owned();
        let bytes = fetch(url, credential, None).await?;
        Ok((filename, bytes))
    }
}

fn https_link(link: &str) -> Result<Url> {
    let error = invalid("Choose an HTTPS subtitle download URL");
    let url = Url::parse(link).map_err(|_| error)?;
    if !link
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        || !permitted_url(&url)
        || link.bytes().any(|b| b < 32 || b == b'\\')
    {
        return Err(error);
    }
    Ok(url)
}

fn permitted_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

fn credential_scope(url: &Url) -> bool {
    url.host_str() == Some(SUBSOURCE) && url.port_or_known_default() == Some(443)
}

async fn fetch(mut url: Url, mut key: Option<&str>, page_host: Option<&str>) -> Result<Vec<u8>> {
    let client = CLIENT.as_ref().ok_or(DOWNLOAD_ERROR)?;
    for step in 0..=10 {
        key = key.filter(|_| credential_scope(&url));
        let mut call = client
            .get(url.clone())
            .header(reqwest::header::USER_AGENT, "torrentx");
        if let Some(key) = key {
            call = call.header("X-API-Key", key);
        }
        let mut response = call.send().await.map_err(|_| DOWNLOAD_ERROR)?;
        if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) && step < 10 {
            let link = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or(HTTP_ERROR)?;
            let new = url
                .join(link)
                .map_err(|_| invalid("Subtitle redirect is not HTTPS"))?;
            if !permitted_url(&new)
                || page_host.is_some_and(|host| {
                    new.host_str() != Some(host) || new.port_or_known_default() != Some(443)
                })
            {
                return Err(invalid("Subtitle redirect is not HTTPS"));
            }
            url = new;
            continue;
        }
        if !response.status().is_success() {
            return Err(HTTP_ERROR);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| DOWNLOAD_ERROR)? {
            if bytes.len() + chunk.len() > LIMIT {
                return Err(invalid("Subtitle response exceeds 8 MiB"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let trimmed = bytes.trim_ascii_start();
        if bytes.is_empty()
            || page_host.is_none()
                && [b"<!doctype html".as_slice(), b"<html"]
                    .iter()
                    .any(|prefix| {
                        trimmed
                            .get(..prefix.len())
                            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
                    })
        {
            return Err(invalid("Subtitle endpoint returned no subtitle content"));
        }
        return Ok(bytes);
    }
    Err(HTTP_ERROR)
}

fn subscene_download_link(page: &[u8]) -> Option<Url> {
    static LINK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"href="(/subtitles/download/[^"]+)""#).unwrap());
    let page = String::from_utf8_lossy(page);
    let link = LINK.captures(&page)?.get(1)?.as_str();
    let url = https_link(&format!("https://{SUBSCENE}{link}")).ok()?;
    url.path()
        .starts_with("/subtitles/download/")
        .then_some(url)
}

fn format(name: &str) -> Option<&'static str> {
    let name = name.rsplit(['/', '\\']).next()?;
    match Path::new(name)
        .extension()?
        .to_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "srt" => Some("srt"),
        "ass" => Some("ass"),
        "ssa" => Some("ssa"),
        "vtt" => Some("vtt"),
        _ => None,
    }
}

fn text_format(bytes: &[u8]) -> Option<&'static str> {
    static SRT: LazyLock<ByteRegex> = LazyLock::new(|| {
        ByteRegex::new(r"[0-9]{1,3}:[0-9]{2}:[0-9]{2}[,.][0-9]{3}\s*-->").unwrap()
    });
    let head = bytes
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(bytes)
        .trim_ascii_start();
    if head.starts_with(b"WEBVTT") {
        Some("vtt")
    } else if bytes.windows(13).any(|s| s == b"[Script Info]")
        && bytes.windows(8).any(|s| s == b"[Events]")
    {
        Some("ass")
    } else {
        SRT.is_match(bytes).then_some("srt")
    }
}

fn save_subtitle(
    mut name: String,
    mut bytes: Vec<u8>,
    dir: &Path,
    basename: Option<&str>,
    member: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Value> {
    if bytes.starts_with(b"PK\x03\x04") {
        match read_archive(&bytes, member)? {
            ArchiveSelection::Required(report) => return Ok(report),
            ArchiveSelection::Selected(selected, content) => {
                name = selected;
                bytes = content;
            }
        }
    } else if member.is_some() {
        return Err(invalid(
            "archive_member was supplied for a non-archive subtitle",
        ));
    }
    let format = format(&name)
        .or_else(|| text_format(&bytes))
        .ok_or(invalid("Response is not a recognized text subtitle"))?;
    let filename = if let Some(basename) = basename {
        format!("{basename}.{format}")
    } else {
        let name = safe_filename(name.rsplit(['/', '\\']).next().unwrap_or_default());
        if Path::new(&name)
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|ext| {
                ["srt", "ass", "ssa", "vtt"]
                    .iter()
                    .any(|val| ext.eq_ignore_ascii_case(val))
            })
        {
            name
        } else {
            format!("subtitle.{format}")
        }
    };
    let diagnosis = crate::media::subtitles::diagnose_encoding(&bytes);
    if cancel.is_cancelled() {
        return Ok(json!({"state":"cancelled"}));
    }
    let output = dir.join(filename);
    write_new(&output, &bytes)?;
    let mut result = json!({"success":true,"state":"completed","files":[output],
        "format":format,"bytes_written":bytes.len(),"timing_status":"unknown"});
    result
        .as_object_mut()
        .unwrap()
        .extend(diagnosis.as_object().unwrap().clone());
    Ok(result)
}

enum ArchiveSelection {
    Required(Value),
    Selected(String, Vec<u8>),
}

fn read_archive(bytes: &[u8], member: Option<&str>) -> Result<ArchiveSelection> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(|_| BAD_ZIP)?;
    if archive.len() > 1000 {
        return Err(invalid("Subtitle archive has too many members"));
    }
    if archive.has_duplicate_names() {
        return Err(invalid("Choose exactly one returned archive_member"));
    }
    let mut candidates = Vec::new();
    for index in 0..archive.len() {
        let entry = archive.by_index_raw(index).map_err(|_| BAD_ZIP)?;
        let name = entry.name().map_err(|_| BAD_ZIP)?;
        if !entry.is_dir()
            && !entry.is_symlink()
            && !name.starts_with("__MACOSX")
            && format(&name).is_some()
        {
            candidates.push((index, name.into_owned(), entry.size()));
        }
    }
    if candidates.is_empty() {
        return Err(invalid("Archive has no supported text subtitles"));
    }
    if member.is_none() && candidates.len() != 1 {
        return Ok(ArchiveSelection::Required(
            json!({"success":false,"state":"needs_selection",
                "archive_members":candidates.iter().map(|(_,name,size)| json!({"name":name,"size_bytes":size})).collect::<Vec<_>>()
            }),
        ));
    }
    let (index, name, size) = candidates
        .into_iter()
        .find(|(_, name, _)| member.is_none_or(|member| member == name))
        .ok_or(invalid("Choose exactly one returned archive_member"))?;
    if size == 0 || size > LIMIT as u64 {
        return Err(invalid("Selected subtitle exceeds 8 MiB or is empty"));
    }
    let mut data = Vec::new();
    archive
        .by_index(index)
        .map_err(|_| BAD_ZIP)?
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| BAD_ZIP)?;
    if data.len() as u64 != size || data.len() > LIMIT {
        return Err(BAD_ZIP);
    }
    Ok(ArchiveSelection::Selected(name, data))
}

fn safe_filename(name: &str) -> String {
    let safe = name
        .chars()
        .map(|c| {
            if c < '\u{20}' || "\\/:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect::<String>();
    let safe = safe
        .trim_matches([' ', '.'])
        .chars()
        .take(180)
        .collect::<String>();
    let stem = safe
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if safe.is_empty()
        || ["con", "prn", "aux", "nul"].contains(&stem.as_str())
        || stem
            .strip_prefix("com")
            .or_else(|| stem.strip_prefix("lpt"))
            .is_some_and(|suffix| suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9'))
    {
        format!("media_{safe}")
    } else {
        safe
    }
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let io_error = |error: std::io::Error| match error.kind() {
        std::io::ErrorKind::AlreadyExists => ("FileExistsError", "FileExistsError"),
        std::io::ErrorKind::PermissionDenied => ("PermissionError", "PermissionError"),
        std::io::ErrorKind::NotADirectory => ("NotADirectoryError", "NotADirectoryError"),
        _ => ("OSError", "OSError"),
    };
    fs::create_dir_all(path.parent().unwrap_or(Path::new("."))).map_err(io_error)?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .map_err(io_error)?;
    if let Err(error) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(io_error(error));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const ARABIC: &[u8] = "\u{feff}[Script Info]\r\nTitle: مثال\r\n[Events]\r\nDialogue: 0,0:00:00.10,0:00:00.80,Default,,0,0,0,,أهلًا\r\n".as_bytes();
    const ENGLISH: &[u8] = b"1\r\n00:00:00,100 --> 00:00:01,100\r\nText\r\n";

    fn archive() -> Vec<u8> {
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, contents) in [
            ("folder/العربية.ass", ARABIC),
            ("English.srt", ENGLISH),
            ("__MACOSX/._English.srt", b"metadata"),
        ] {
            writer.start_file(name, options).unwrap();
            writer.write_all(contents).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn explicit_archive_selection_preserves_arabic_ass_and_prevents_overwrite() {
        let directory = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let bytes = archive();
        let required = save_subtitle(
            "file.zip".into(),
            bytes.clone(),
            directory.path(),
            None,
            None,
            &cancel,
        )
        .unwrap();
        assert_eq!(
            required,
            json!({"success":false,"state":"needs_selection","archive_members":[
                {"name":"folder/العربية.ass","size_bytes":ARABIC.len()},
                {"name":"English.srt","size_bytes":ENGLISH.len()}
            ]})
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
        let wrong = save_subtitle(
            "file.zip".into(),
            bytes.clone(),
            directory.path(),
            None,
            Some("العربية.ass"),
            &cancel,
        )
        .unwrap_err();
        assert_eq!(wrong.1, "Choose exactly one returned archive_member");
        let selected = save_subtitle(
            "file.zip".into(),
            bytes.clone(),
            directory.path(),
            None,
            Some("folder/العربية.ass"),
            &cancel,
        )
        .unwrap();
        let output = directory.path().join("العربية.ass");
        assert_eq!(selected["files"], json!([output]));
        assert_eq!(selected["format"], "ass");
        assert_eq!(selected["timing_status"], "unknown");
        assert_eq!(fs::read(&output).unwrap(), ARABIC);
        let existing = save_subtitle(
            "file.zip".into(),
            bytes,
            directory.path(),
            None,
            Some("folder/العربية.ass"),
            &cancel,
        )
        .unwrap_err();
        assert_eq!(existing.0, "FileExistsError");
        assert_eq!(fs::read(&output).unwrap(), ARABIC);
    }

    #[test]
    fn detects_extensionless_vtt_and_diagnoses_without_changing_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let bytes =
            "\u{feff}WEBVTT\r\n\r\n00:00:00.000 --> 00:00:01.000\r\nØ£Ù‡Ù„Ù‹Ø§\r\n".as_bytes();
        let result = save_subtitle(
            "567".into(),
            bytes.to_vec(),
            directory.path(),
            None,
            None,
            &cancel,
        )
        .unwrap();
        assert_eq!(result["format"], "vtt");
        assert_eq!(result["encoding_status"], "suspected_mojibake");
        assert_eq!(
            fs::read(directory.path().join("subtitle.vtt")).unwrap(),
            bytes
        );
        assert!(
            save_subtitle(
                "doc.txt".into(),
                b"unknown file".to_vec(),
                directory.path(),
                None,
                None,
                &cancel
            )
            .is_err()
        );
    }

    #[test]
    fn scopes_subsource_credentials_and_subscene_links() {
        assert!(credential_scope(
            &https_link("https://api.subsource.net/api/v1/file").unwrap()
        ));
        assert!(!credential_scope(
            &https_link("https://api.subsource.net:444/file").unwrap()
        ));
        assert!(!credential_scope(
            &https_link("https://subtitles.invalid/api.subsource.net").unwrap()
        ));
        assert!(https_link("https://api.subsource.net@subtitles.invalid/a").is_err());
        assert!(https_link("http://subtitles.invalid/file").is_err());
        let link = subscene_download_link(
            br#"<!DOCTYPE html><html><a href="/subtitles/download/123">download</a></html>"#,
        )
        .unwrap();
        assert_eq!(
            link.as_str(),
            "https://sub-scene.com/subtitles/download/123"
        );
        assert!(
            subscene_download_link(br#"<a href="/subtitles/download/../../unexpected">x</a>"#)
                .is_none()
        );
    }

    #[tokio::test]
    async fn stores_the_final_job_failure_without_creating_a_subtitle() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path().join("profile");
        let output = directory.path().join("output");
        let request = json!({"output_dir":output,
            "subtitle":{"provider":"subdl","download_url":"http://example.invalid/subtitle.srt"}});
        let reply = download(request, Some(&profile), CancellationToken::new()).await;
        assert_eq!(reply["state"], "failed");
        assert_eq!(
            reply["error"]["message"],
            "Choose an HTTPS subtitle download URL"
        );
        let id = reply["job_id"].as_str().unwrap();
        let data = fs::read(
            profile
                .join("torrentx-execution")
                .join(format!("{id}.json")),
        )
        .unwrap();
        let record = serde_json::from_slice::<Value>(&data).unwrap();
        assert_eq!(record["result"]["error"], reply["error"]);
        assert!(!output.exists());
    }
}
