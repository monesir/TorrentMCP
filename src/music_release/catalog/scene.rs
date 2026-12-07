//! Scene.org's official directory and search surfaces for published music-group releases.
use super::VerifiedSample;
use crate::{
    music_release::{fetch, fetch_body},
    torrent::media_kind,
};
use scraper::{Html, Selector};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;

const ARCHIVE_HOST: &str = "archive.scene.org";
const RIGHTSHOLDER_INFO: &str = "https://files.scene.org/faq/#redistribution";

fn group_root(group: &str) -> Result<Url, &'static str> {
    let mut url = Url::parse("https://archive.scene.org/pub/music/groups")
        .map_err(|_| "invalid_scene_archive_request")?;
    url.path_segments_mut()
        .map_err(|_| "invalid_scene_archive_request")?
        .push(group)
        .push("");
    Ok(url)
}

fn encode_path(root: &Url, relative: &str) -> Option<Url> {
    if relative.contains(['\\', '\0'])
        || relative.split('/').any(|segment| {
            segment.is_empty()
                || segment == "."
                || segment == ".."
                || segment.chars().any(char::is_control)
        })
    {
        return None;
    }
    let mut link = root.clone();
    link.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .extend(relative.split('/'));
    Some(link)
}

fn file_kind(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    let extension = lower.rsplit_once('.')?.1;
    if media_kind(name) == "audio" {
        Some("audio")
    } else if matches!(
        extension,
        "mod"
            | "xm"
            | "it"
            | "s3m"
            | "mptm"
            | "mtm"
            | "med"
            | "ult"
            | "669"
            | "stm"
            | "mo3"
            | "umx"
            | "m15"
            | "okt"
            | "far"
            | "dsm"
            | "amf"
            | "gdm"
            | "ahx"
            | "digi"
    ) {
        Some("tracker_module")
    } else if matches!(extension, "zip" | "lha" | "lzh" | "rar" | "7z")
        && !["(exe)", "win32", "sfx.", "_windows", "-windows"]
            .iter()
            .any(|term| lower.contains(term))
    {
        Some("music_archive")
    } else {
        None
    }
}

fn scene_asset(url: &Url, root: &Url, filename: &str, bytes: Option<u64>) -> Option<Value> {
    let kind = file_kind(filename)?;
    if url.scheme() != "https"
        || url.host_str() != Some(ARCHIVE_HOST)
        || !url.path().starts_with(root.path())
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path().contains("%2F")
        || url.path().contains("%2f")
        || url.path().contains("%5C")
        || url.path().contains("%5c")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    Some(json!({"title":filename,"file_kind":kind,"size_bytes":bytes,
        "source_url":root.as_str(),"rights_info":RIGHTSHOLDER_INFO,
        "reference":{"kind":"https","uri":url.as_str()}}))
}

fn listing(body: &[u8], root: &Url) -> Result<Vec<Value>, &'static str> {
    let html = std::str::from_utf8(body).map_err(|_| "invalid_scene_directory")?;
    let doc = Html::parse_document(html);
    let select = Selector::parse("a[href]").map_err(|_| "invalid_scene_directory_selector")?;
    Ok(doc
        .select(&select)
        .filter_map(|anchor| {
            let href = anchor.attr("href")?;
            if !href.ends_with('/') && !href.contains(['/', '\\']) {
                let url = root.join(href).ok()?;
                let label = anchor.text().collect::<String>();
                return scene_asset(&url, root, label.trim(), None);
            }
            None
        })
        .collect())
}

fn recorded_asset(sample: &VerifiedSample, root: &Url) -> Option<Value> {
    let url = encode_path(root, &sample.file)?;
    let name = sample.file.rsplit('/').next()?;
    let mut row = scene_asset(&url, root, name, Some(sample.bytes))?;
    row["evidence"] = json!("verified_catalog_sample");
    row["sha256"] = json!(sample.sha256);
    if let Some(title) = &sample.release_title {
        row["sample_audio_title"] = json!(title);
    }
    Some(row)
}

pub(super) async fn search(
    source_id: &str,
    group: &str,
    query: Option<&str>,
    limit: usize,
    sample: Option<&VerifiedSample>,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    let root = group_root(group)?;
    let verified = sample
        .filter(|sample| sample.item == group)
        .and_then(|sample| recorded_asset(sample, &root));
    let (rows, error) = if let Some(query) = query {
        let url =
            Url::parse_with_params("https://files.scene.org/api/search/", [("q", query.trim())])
                .map_err(|_| "invalid_scene_archive_request")?;
        match fetch(url, cancel).await {
            Ok(data) => {
                let prefix = format!("/music/groups/{group}/");
                let rows = data["files"]
                    .as_array()
                    .ok_or("invalid_scene_search_response")?
                    .iter()
                    .filter_map(|item| {
                        let path = item["fullPath"].as_str()?.strip_prefix(&prefix)?;
                        let url = encode_path(&root, path)?;
                        scene_asset(&url, &root, path.rsplit('/').next()?, item["size"].as_u64())
                    })
                    .collect();
                (rows, None)
            }
            Err("cancelled") => return Err("cancelled"),
            Err(error) => (Vec::new(), Some(error)),
        }
    } else {
        match fetch_body(root.clone(), "text/html", cancel).await {
            Ok(body) => (listing(&body, &root)?, None),
            Err("cancelled") => return Err("cancelled"),
            Err(error) => (Vec::new(), Some(error)),
        }
    };
    let mut rows = rows;
    if let Some(verified) = verified {
        let match_sample = query.is_none_or(|query| {
            let needle = query.trim().to_lowercase();
            [&verified["title"], &verified["sample_audio_title"]]
                .iter()
                .any(|value| {
                    value
                        .as_str()
                        .is_some_and(|text| text.to_lowercase().contains(&needle))
                })
        });
        if match_sample {
            rows.retain(|row| row["reference"] != verified["reference"]);
            rows.insert(0, verified);
        }
    }
    let total = rows.len();
    rows.truncate(limit);
    Ok(
        json!({"state":if error.is_some() {"partial"} else {"completed"},
        "backend":"scene_archive","source_id":source_id,"catalog_error":error,
        "truncated":total>limit,"releases":rows}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_listing_accepts_audio_and_music_archives_without_crossing_catalogs() {
        let root = group_root("example").unwrap();
        let markup = br#"<a href="../sibling/other.ogg">other.ogg</a>
            <a href="abc.mp3">abc.mp3</a><a href="module.xm">module.xm</a>
            <a href="album.zip">album.zip</a><a href="installer.exe">installer.exe</a>
            <a href="run-sfx.zip">run-sfx.zip</a><a href="%2fother.mp3">other.mp3</a>"#;
        let rows = listing(markup, &root).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1]["file_kind"], "tracker_module");
        assert_eq!(rows[2]["file_kind"], "music_archive");
        assert!(encode_path(&root, "dir/../foreign.mod").is_none());
    }

    #[test]
    fn every_registered_scene_group_exposes_its_recorded_download() {
        for catalog in super::super::registry()
            .unwrap()
            .iter()
            .filter(|entry| entry.backend == "scene_archive")
        {
            let group = catalog.id.strip_prefix("scene-").unwrap();
            let sample = catalog.verified_sample.as_ref().unwrap();
            assert_eq!(sample.item, group);
            let row = recorded_asset(sample, &group_root(group).unwrap())
                .unwrap_or_else(|| panic!("Invalid verified Scene reference for {group}"));
            assert_eq!(row["size_bytes"], sample.bytes);
            assert_eq!(row["sha256"], sample.sha256);
            assert_eq!(row["reference"]["kind"], "https");
        }
    }
}
