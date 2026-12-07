//! Independently selectable music catalogs and their public audio references.
use super::{archive_identifier, archive_license, fetch, quoted};
use crate::torrent::media_kind;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::OnceLock;
use tokio_util::sync::CancellationToken;

const COMMONS_ID: &str = "commons-arabic-songs";
const REGISTRY: &str = include_str!("../../resources/music-catalogs.json");
static CATALOGS: OnceLock<Result<Vec<Catalog>, serde_json::Error>> = OnceLock::new();

#[derive(Deserialize, serde::Serialize)]
struct Catalog {
    id: String,
    name: String,
    scope: String,
    backend: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    verified_sample: Option<VerifiedSample>,
}

#[derive(Deserialize, serde::Serialize)]
struct VerifiedSample {
    item: String,
    file: String,
    bytes: u64,
    sha256: String,
}

pub(super) fn list(arabic_only: bool, offset: usize, limit: usize) -> Result<Value, &'static str> {
    let registry = CATALOGS
        .get_or_init(|| serde_json::from_str(REGISTRY))
        .as_ref()
        .map_err(|_| "invalid_music_catalog_registry")?;
    let in_scope = |catalog: &&Catalog| !arabic_only || catalog.scope == "arabic";
    let total = registry.iter().filter(in_scope).count();
    // Sample hashes remain in the registry for audits without inflating discovery results.
    let rows: Vec<_> = registry
        .iter()
        .filter(in_scope)
        .skip(offset)
        .take(limit)
        .map(|catalog| {
            json!({
                "source_id":catalog.id,"name":catalog.name,"scope":catalog.scope,
                "backend":catalog.backend,"download_verified":catalog.verified_sample.is_some()
            })
        })
        .collect();
    Ok(
        json!({"state":"completed","total":total,"offset":offset,"catalogs":rows,
        "next_offset":(offset.saturating_add(rows.len()) < total).then(|| offset + rows.len())}),
    )
}

pub(super) async fn search(
    source_id: &str,
    query: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    if source_id == COMMONS_ID {
        return commons_arabic(query, limit, cancel).await;
    }
    if !archive_identifier(source_id) {
        return Err("invalid_music_catalog_id");
    }
    let mut expression = format!(
        "collection:{} AND mediatype:audio AND licenseurl:*creativecommons.org* AND -collection:stream_only",
        quoted(source_id)
    );
    if let Some(query) = query {
        let title = quoted(query.trim());
        expression.push_str(&format!(
            " AND (title:{title} OR creator:{title} OR subject:{title})"
        ));
    }
    let address = reqwest::Url::parse_with_params(
        "https://archive.org/advancedsearch.php",
        [
            ("q", expression.as_str()),
            ("rows", &limit.to_string()),
            ("output", "json"),
            ("fl[]", "identifier"),
            ("fl[]", "title"),
            ("fl[]", "creator"),
            ("fl[]", "licenseurl"),
        ],
    )
    .map_err(|_| "invalid_archive_request")?;
    let data = fetch(address, cancel).await?;
    let response = &data["response"];
    let docs = response["docs"]
        .as_array()
        .ok_or("invalid_archive_search_response")?;
    let rows: Vec<_> = docs.iter().take(limit).filter_map(|item| {
        let identifier = item["identifier"].as_str().filter(|id| archive_identifier(id))?;
        let license = archive_license(item)?;
        Some(json!({"identifier":identifier,"title":item["title"],"artist":item["creator"],
            "license_claim":license.as_str(),"source_url":format!("https://archive.org/details/{identifier}")}))
    }).collect();
    Ok(
        json!({"state":"completed","backend":"internet_archive","source_id":source_id,
        "total_candidates":response["numFound"],"releases":rows}),
    )
}

fn flag(value: &Value) -> bool {
    value
        .as_bool()
        .unwrap_or_else(|| value.as_str().is_some_and(|v| v == "true" || v == "1"))
}

fn archive_audio_file(file: &Value, identifier: &str) -> Option<Value> {
    let name = file["name"].as_str()?;
    if name.len() > 1024
        || name.contains(['\\', '\0'])
        || flag(&file["private"])
        || name.split('/').any(|part| {
            part.is_empty() || part == "." || part == ".." || part.chars().any(char::is_control)
        })
    {
        return None;
    }
    if media_kind(name) != "audio" {
        return None;
    }
    let bytes = file["size"]
        .as_u64()
        .or_else(|| file["size"].as_str()?.parse().ok())?;
    if bytes == 0 {
        return None;
    }
    let mut url = reqwest::Url::parse("https://archive.org/download").ok()?;
    url.path_segments_mut()
        .ok()?
        .push(identifier)
        .extend(name.split('/'));
    Some(
        json!({"file_name":name,"size_bytes":bytes,"format":file["format"],
        "archive_origin":file["source"],"sha1":file["sha1"],
        "reference":{"kind":"https","uri":url.as_str()}}),
    )
}

fn archive_collection(metadata: &Value, source_id: &str) -> bool {
    match &metadata["collection"] {
        Value::String(value) => value == source_id,
        Value::Array(values) => values.iter().any(|value| value == source_id),
        _ => false,
    }
}

pub(super) fn archive_files(
    data: &Value,
    identifier: &str,
    source_id: Option<&str>,
    file_name: Option<&str>,
    limit: usize,
) -> Result<Value, &'static str> {
    let metadata = &data["metadata"];
    if metadata["identifier"] != identifier || metadata["mediatype"] != "audio" {
        return Err("archive_audio_item_identity_mismatch");
    }
    if source_id.is_some_and(|source| !archive_collection(metadata, source)) {
        return Err("archive_item_not_in_selected_catalog");
    }
    if flag(&data["is_dark"])
        || flag(&data["is_restricted"])
        || flag(&metadata["access-restricted-item"])
        || archive_collection(metadata, "stream_only")
    {
        return Err("archive_item_not_downloadable");
    }
    let license =
        archive_license(metadata).ok_or("archive_item_has_no_recognized_license_claim")?;
    let files = data["files"].as_array().ok_or("invalid_archive_manifest")?;
    let mut matching = files
        .iter()
        .filter(|file| file_name.is_none_or(|name| file["name"] == name))
        .filter_map(|file| archive_audio_file(file, identifier));
    let rows: Vec<_> = matching.by_ref().take(limit).collect();
    if rows.is_empty() {
        return Err("archive_downloadable_audio_not_listed");
    }
    Ok(
        json!({"state":"completed","backend":"internet_archive","source_id":source_id,
        "identifier":identifier,"title":metadata["title"],"artist":metadata["creator"],
        "license_claim":license.as_str(),"source_url":format!("https://archive.org/details/{identifier}"),
        "truncated":matching.next().is_some(),"files":rows}),
    )
}

async fn commons_arabic(
    query: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    let url = reqwest::Url::parse_with_params(
        "https://commons.wikimedia.org/w/api.php",
        [
            ("action", "query"),
            ("format", "json"),
            ("formatversion", "2"),
            ("generator", "categorymembers"),
            ("gcmtitle", "Category:Arabic songs"),
            ("gcmtype", "file"),
            ("gcmlimit", "40"),
            ("prop", "imageinfo"),
            ("iiprop", "url|mime|size|sha1|extmetadata"),
            ("iiextmetadatafilter", "LicenseShortName|LicenseUrl"),
        ],
    )
    .map_err(|_| "invalid_commons_request")?;
    let response = fetch(url, cancel).await?;
    let pages = response["query"]["pages"]
        .as_array()
        .ok_or("invalid_commons_catalog_response")?;
    let query = query.map(str::to_lowercase);
    let mut entries = pages.iter().filter_map(|page| {
        let name = page["title"].as_str()?.strip_prefix("File:")?;
        if query
            .as_ref()
            .is_some_and(|word| !name.to_lowercase().contains(word))
        {
            return None;
        }
        if media_kind(name) != "audio" {
            return None;
        }
        let media = &page["imageinfo"][0];
        let label = media["extmetadata"]["LicenseShortName"]["value"].as_str()?;
        if !label.starts_with("CC ") && !matches!(label, "Public domain" | "GFDL") {
            return None;
        }
        let mut raw = reqwest::Url::parse(media["url"].as_str()?).ok()?;
        if raw.scheme() != "https"
            || raw.host_str() != Some("upload.wikimedia.org")
            || !raw.path().starts_with("/wikipedia/commons/")
            || !raw.username().is_empty()
            || raw.password().is_some()
        {
            return None;
        }
        raw.set_query(None);
        raw.set_fragment(None);
        let mut source_url = reqwest::Url::parse("https://commons.wikimedia.org/wiki").ok()?;
        source_url
            .path_segments_mut()
            .ok()?
            .push(page["title"].as_str()?);
        Some(
            json!({"title":name,"source_url":source_url.as_str(),"license_claim":label,
            "license_url":media["extmetadata"]["LicenseUrl"]["value"],"size_bytes":media["size"],
            "sha1_base36":media["sha1"],"reference":{"kind":"https","uri":raw.as_str()}}),
        )
    });
    let rows: Vec<_> = entries.by_ref().take(limit).collect();
    Ok(
        json!({"state":"completed","backend":"wikimedia_commons","source_id":COMMONS_ID,
        "truncated":response.get("continue").is_some() || entries.next().is_some(),"releases":rows}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_selection_is_scoped_encoded_and_audio_only() {
        let mut item = json!({"metadata":{"identifier":"album","mediatype":"audio",
            "collection":["label1"],"licenseurl":"https://creativecommons.org/licenses/by/4.0/"},
            "files":[{"name":"Disc 1/a #1.mp3","size":"123"},{"name":"extra.exe","size":"5"},
            {"name":"../evil.mp3","size":"124"},{"name":"private.flac","private":"true","size":"125"}]});
        assert!(archive_files(&item, "album", Some("wrong"), None, 8).is_err());
        let result = archive_files(&item, "album", Some("label1"), None, 8).unwrap();
        assert_eq!(result["files"].as_array().unwrap().len(), 1);
        assert_eq!(
            result["files"][0]["reference"]["uri"],
            "https://archive.org/download/album/Disc%201/a%20%231.mp3"
        );
        assert!(archive_files(&item, "album", Some("label1"), Some("private.flac"), 8).is_err());
        item["metadata"]["access-restricted-item"] = json!("true");
        assert!(archive_files(&item, "album", Some("label1"), None, 8).is_err());
    }

    #[test]
    fn catalog_identifiers_are_unique_and_paged() {
        let rows: Vec<Catalog> = serde_json::from_str(REGISTRY).unwrap();
        let ids: std::collections::BTreeSet<_> = rows.iter().map(|catalog| &catalog.id).collect();
        assert_eq!(ids.len(), rows.len());
        assert!(rows.iter().all(|catalog| archive_identifier(&catalog.id)));
        assert_eq!(list(false, 0, 1).unwrap()["next_offset"], 1);
        assert!(list(false, usize::MAX, 1).unwrap()["next_offset"].is_null());
    }
}
