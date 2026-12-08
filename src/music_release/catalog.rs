//! Independently selectable music catalogs and their public audio references.
mod andalusian;
mod historic_arabic;
mod incompetech;
mod open_music_archive;
mod scene;

use super::{archive_identifier, archive_license, fetch, quoted};
use crate::torrent::media_kind;
use futures_util::future::join_all;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::OnceLock;
use tokio_util::sync::CancellationToken;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

const COMMONS_ID: &str = "commons-arabic-songs";
const NCSTATE_HOST: &str = "lebanesestudies.omeka.chass.ncsu.edu";
const NCSTATE_COLLECTIONS: [(&str, u64); 2] =
    [("ncstate-lebanese-78", 127), ("ncstate-arab-music", 31)];
const NCSTATE_PAGE_SIZE: usize = 5;
const NCSTATE_METADATA_LIMIT: usize = 100;
const REGISTRY: &str = include_str!("../../resources/music-catalogs.json");
static CATALOGS: OnceLock<Result<Vec<Catalog>, serde_json::Error>> = OnceLock::new();

#[derive(Deserialize, serde::Serialize)]
struct Catalog {
    id: String,
    name: String,
    scope: String,
    backend: String,
    #[serde(default)]
    genres: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verified_sample: Option<VerifiedSample>,
}

#[derive(Deserialize, serde::Serialize)]
struct VerifiedSample {
    item: String,
    file: String,
    bytes: u64,
    sha256: String,
    release_title: Option<String>,
    license_claim: Option<String>,
}

fn normalize_recording_query(text: &str) -> String {
    let folded: String = text
        .nfkd()
        .filter(|ch| !is_combining_mark(*ch) && *ch != 'ـ')
        .flat_map(char::to_lowercase)
        .map(|ch| match ch {
            'ى' => 'ي',
            ch if ch.is_alphanumeric() => ch,
            _ => ' ',
        })
        .collect();
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn registry() -> Result<&'static [Catalog], &'static str> {
    CATALOGS
        .get_or_init(|| serde_json::from_str(REGISTRY))
        .as_ref()
        .map(Vec::as_slice)
        .map_err(|_| "invalid_music_catalog_registry")
}

pub(super) fn list(
    arabic_only: bool,
    genre: Option<&str>,
    offset: usize,
    limit: usize,
) -> Result<Value, &'static str> {
    let registry = registry()?;
    let in_scope = |catalog: &&Catalog| {
        (!arabic_only || catalog.scope == "arabic")
            && genre.is_none_or(|genre| {
                catalog
                    .genres
                    .iter()
                    .any(|value| value.eq_ignore_ascii_case(genre))
            })
    };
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
            "backend":catalog.backend,"genres":catalog.genres,
            "download_verified":catalog.verified_sample.is_some()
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
    offset: usize,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    if let Some(collection) = historic_arabic::Collection::from_source(source_id) {
        return collection.search(query, offset, limit);
    }
    if source_id == andalusian::ID {
        return andalusian::search(query, offset, limit);
    }
    if let Some((_, collection)) = NCSTATE_COLLECTIONS.iter().find(|(id, _)| *id == source_id) {
        return ncstate_arabic(source_id, *collection, query, offset, limit, cancel).await;
    }
    if offset != 0 {
        return Err("catalog_pagination_not_supported");
    }
    if source_id == COMMONS_ID {
        return commons_arabic(query, limit, cancel).await;
    }
    if source_id == open_music_archive::ID {
        return open_music_archive::search(query, limit, cancel).await;
    }
    if source_id == incompetech::ID {
        return incompetech::search(query, limit, cancel).await;
    }
    if let Some(group) = source_id.strip_prefix("scene-") {
        if !archive_identifier(group) {
            return Err("invalid_music_catalog_id");
        }
        let sample = registry()?
            .iter()
            .find(|catalog| catalog.id == source_id)
            .and_then(|catalog| catalog.verified_sample.as_ref());
        return scene::search(source_id, group, query, limit, sample, cancel).await;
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
    let data = match fetch(address, cancel).await {
        Ok(data) => data,
        Err(error @ ("catalog_unavailable" | "catalog_timeout" | "catalog_busy")) => {
            return catalog_sample(source_id, query, error);
        }
        Err(error) => return Err(error),
    };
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

fn catalog_sample(
    source_id: &str,
    query: Option<&str>,
    error: &'static str,
) -> Result<Value, &'static str> {
    let catalog = registry()?
        .iter()
        .find(|value| value.id == source_id)
        .ok_or(error)?;
    let sample = catalog.verified_sample.as_ref().ok_or(error)?;
    let title = sample.release_title.as_deref().unwrap_or(&sample.file);
    let rows = if query
        .is_none_or(|query| title.to_lowercase().contains(&query.trim().to_lowercase()))
    {
        let reference =
            archive_download_url(&sample.item, &sample.file).ok_or("invalid_catalog_sample")?;
        vec![json!({"identifier":sample.item, "title":title,
            "source_url":format!("https://archive.org/details/{}", sample.item),
            "license_claim":sample.license_claim,"evidence":"verified_catalog_sample",
            "recorded_file":{"file_name":sample.file,"size_bytes":sample.bytes,"sha256":sample.sha256,
                "reference":{"kind":"https","uri":reference.as_str()}}})]
    } else {
        Vec::new()
    };
    Ok(
        json!({"state":"partial","backend":"internet_archive","source_id":source_id,
        "catalog_error":error,"releases":rows}),
    )
}

fn omeka_field<'a>(item: &'a Value, field: &str) -> Option<&'a str> {
    item["element_texts"]
        .as_array()?
        .iter()
        .find(|entry| entry["element"]["name"] == field)?["text"]
        .as_str()
}

fn ncstate_attachment(file: &Value, item: u64) -> Option<Value> {
    if file["item"]["id"] != item || !file["mime_type"].as_str()?.starts_with("audio/") {
        return None;
    }
    let url = reqwest::Url::parse(file["file_urls"]["original"].as_str()?).ok()?;
    if url.scheme() != "https"
        || url.host_str() != Some(NCSTATE_HOST)
        || !url.path().starts_with("/files/original/")
        || url.query().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    Some(json!({
        "file_name":file["original_filename"],"size_bytes":file["size"],
        "reference":{"kind":"https","uri":url.as_str()}
    }))
}

fn ncstate_recording(item: &Value, collection: u64) -> Option<(u64, &str, Option<&str>, &str)> {
    if item["collection"]["id"] != collection
        || item["public"] != true
        || !omeka_field(item, "Language")?
            .trim()
            .eq_ignore_ascii_case("arabic")
        || !omeka_field(item, "Type")?
            .trim()
            .eq_ignore_ascii_case("sound")
    {
        return None;
    }
    let rights = omeka_field(item, "Rights").filter(|rights| !rights.trim().is_empty())?;
    Some((
        item["id"].as_u64()?,
        omeka_field(item, "Title")?,
        omeka_field(item, "Creator"),
        rights,
    ))
}

async fn ncstate_arabic(
    source_id: &str,
    collection: u64,
    query: Option<&str>,
    offset: usize,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    let mut params = vec![
        ("collection", collection.to_string()),
        ("per_page", NCSTATE_METADATA_LIMIT.to_string()),
    ];
    if let Some(query) = query {
        params.push(("search", query.trim().to_owned()));
    }
    let url = reqwest::Url::parse_with_params(&format!("https://{NCSTATE_HOST}/api/items"), params)
        .map_err(|_| "invalid_ncstate_request")?;
    let data = fetch(url, cancel).await?;
    let items = data.as_array().ok_or("invalid_ncstate_catalog_response")?;
    let candidates: Vec<_> = items
        .iter()
        .filter_map(|item| ncstate_recording(item, collection))
        .collect();
    let total = candidates.len();
    let selected = candidates
        .into_iter()
        .skip(offset)
        .take(limit.min(NCSTATE_PAGE_SIZE));
    let mut requests = Vec::new();
    for (id, title, artist, rights) in selected {
        requests.push(async move {
            let url = reqwest::Url::parse(&format!("https://{NCSTATE_HOST}/api/files?item={id}"))
                .map_err(|_| "invalid_ncstate_request")?;
            let attached = fetch(url, cancel).await?;
            let files: Vec<_> = attached
                .as_array()
                .ok_or("invalid_ncstate_files_response")?
                .iter()
                .filter_map(|file| ncstate_attachment(file, id))
                .collect();
            Ok::<_, &'static str>((!files.is_empty()).then(|| {
                json!({
                    "identifier":id, "title":title, "artist":artist, "rights":rights,
                    "source_url":format!("https://{NCSTATE_HOST}/items/show/{id}"), "files":files
                })
            }))
        });
    }
    let attachments = join_all(requests).await;
    let next = offset.saturating_add(attachments.len());
    let mut rows = Vec::new();
    let mut partial = items.len() == NCSTATE_METADATA_LIMIT;
    for attachment in attachments {
        match attachment {
            Ok(Some(row)) => rows.push(row),
            Ok(None) => {}
            Err("cancelled") => return Err("cancelled"),
            Err(_) => partial = true,
        }
    }
    Ok(json!({
        "state":if partial {"partial"} else {"completed"}, "backend":"ncstate_omeka",
        "source_id":source_id, "offset":offset, "total_candidates":total,
        "next_offset":(next < total).then_some(next), "releases":rows
    }))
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
    let url = archive_download_url(identifier, name)?;
    Some(
        json!({"file_name":name,"size_bytes":bytes,"format":file["format"],
        "archive_origin":file["source"],"sha1":file["sha1"],
        "reference":{"kind":"https","uri":url.as_str()}}),
    )
}

fn archive_download_url(identifier: &str, name: &str) -> Option<reqwest::Url> {
    if !archive_identifier(identifier)
        || name.contains(['\\', '\0'])
        || name.split('/').any(|part| {
            part.is_empty() || part == "." || part == ".." || part.chars().any(char::is_control)
        })
    {
        return None;
    }
    let mut url = reqwest::Url::parse("https://archive.org/download").ok()?;
    url.path_segments_mut()
        .ok()?
        .push(identifier)
        .extend(name.split('/'));
    Some(url)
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
    if source_id.is_some_and(|source| {
        if let Some(collection) = historic_arabic::Collection::from_source(source) {
            !collection.matches_item(metadata, identifier)
        } else {
            !archive_collection(metadata, source)
        }
    }) {
        return Err("archive_item_not_in_selected_catalog");
    }
    if flag(&data["is_dark"])
        || flag(&data["is_restricted"])
        || flag(&metadata["access-restricted-item"])
        || archive_collection(metadata, "stream_only")
    {
        return Err("archive_item_not_downloadable");
    }
    let item_license = archive_license(metadata);
    let corpus_license = source_id == Some(andalusian::ID) && andalusian::includes(identifier);
    let (license, license_source) = if let Some(license) = &item_license {
        (
            license.as_str(),
            format!("https://archive.org/details/{identifier}"),
        )
    } else if corpus_license {
        (andalusian::LICENSE, andalusian::LICENSE_SOURCE.to_owned())
    } else {
        return Err("archive_item_has_no_recognized_license_claim");
    };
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
        "license_claim":license,"license_source":license_source,"source_url":format!("https://archive.org/details/{identifier}"),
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
            "sha1":media["sha1"],"reference":{"kind":"https","uri":raw.as_str()}}),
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
        assert_eq!(list(false, None, 0, 1).unwrap()["next_offset"], 1);
        assert!(list(false, None, usize::MAX, 1).unwrap()["next_offset"].is_null());
    }

    #[test]
    fn ncstate_only_lists_documented_public_arabic_sound() {
        let mut item = json!({"id":847,"public":true,"collection":{"id":31},"element_texts":[
            {"element":{"name":"Title"},"text":"America Ya Hilwa"},
            {"element":{"name":"Language"},"text":"Arabic"},
            {"element":{"name":"Type"},"text":"Sound"},
            {"element":{"name":"Rights"},"text":"Educational use with source credit"}
        ]});
        assert_eq!(ncstate_recording(&item, 31).unwrap().0, 847);
        assert!(ncstate_recording(&item, 127).is_none());
        item["element_texts"][2]["text"] = json!("Image");
        assert!(ncstate_recording(&item, 31).is_none());
        item["element_texts"][2]["text"] = json!("Sound");
        item["element_texts"][3]["text"] = json!("");
        assert!(ncstate_recording(&item, 31).is_none());
    }

    #[test]
    fn ncstate_files_must_belong_to_the_item_and_use_its_audio_host() {
        let mut file = json!({"item":{"id":42},"mime_type":"audio/mpeg","size":100,
            "file_urls":{"original":format!("https://{NCSTATE_HOST}/files/original/verified.mp3")}});
        assert_eq!(ncstate_attachment(&file, 42).unwrap()["size_bytes"], 100);
        assert!(ncstate_attachment(&file, 41).is_none());
        file["file_urls"]["original"] =
            json!("https://elsewhere.example/files/original/foreign.mp3");
        assert!(ncstate_attachment(&file, 42).is_none());
    }

    #[test]
    fn corpus_license_requires_a_known_recording_and_its_selected_collection() {
        let id = "BrihiOrchestra_RTM1960s_DarjIstihlal";
        let item = json!({
            "metadata":{"identifier":id,"mediatype":"audio","collection":[andalusian::ID]},
            "files":[{"name":"song.mp3","size":"8"}]
        });
        assert!(archive_files(&item, id, None, None, 1).is_err());
        let selected = archive_files(&item, id, Some(andalusian::ID), None, 1).unwrap();
        assert_eq!(selected["license_source"], andalusian::LICENSE_SOURCE);
        let mut foreign = item;
        foreign["metadata"]["identifier"] = json!("foreign");
        assert!(archive_files(&foreign, "foreign", Some(andalusian::ID), None, 1).is_err());
    }
}
