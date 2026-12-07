//! Edition identity and file-level evidence for agent-selected music releases.
mod catalog;

use crate::torrent::media_kind;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
    time::Duration,
};
use tokio::{sync::Mutex, time::Instant};
use tokio_util::sync::CancellationToken;

const BASE: &str = "https://musicbrainz.org/ws/2/release";
const USER_AGENT: &str = "TorrentX/0.8.7 (https://github.com/monesir/TorrentMCP)";
const MAX_BODY: usize = 2 * 1024 * 1024;
static CLIENT: OnceLock<Result<reqwest::Client, reqwest::Error>> = OnceLock::new();
static NEXT_REQUEST: Mutex<Option<Instant>> = Mutex::const_new(None);

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Search {
        artist: String,
        album: String,
        year: Option<u16>,
        #[serde(default = "default_limit")]
        limit: usize,
    },
    Details {
        release_id: String,
    },
    ArchiveItem {
        identifier: String,
    },
    Catalogs {
        #[serde(default)]
        arabic_only: bool,
        genre: Option<String>,
        #[serde(default)]
        offset: usize,
        #[serde(default = "default_limit")]
        limit: usize,
    },
    CatalogSearch {
        source_id: String,
        query: Option<String>,
        #[serde(default)]
        offset: usize,
        #[serde(default = "default_limit")]
        limit: usize,
    },
    ArchiveFiles {
        identifier: String,
        source_id: Option<String>,
        file_name: Option<String>,
        #[serde(default = "default_limit")]
        limit: usize,
    },
    Assess {
        files: Vec<File>,
        expected_tracks_per_disc: Vec<u16>,
        #[serde(default)]
        selected_tracks: Vec<Track>,
        #[serde(default)]
        requirements: Requirements,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    id: usize,
    path: String,
    size_bytes: u64,
    // Direct copies from torrent_files may contain presentation evidence.
    #[serde(rename = "media_kind")]
    _media_kind: Option<String>,
    #[serde(rename = "role")]
    _role: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Track {
    file_id: usize,
    disc: u16,
    track: u16,
    audio: Option<Audio>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Audio {
    codec: Option<String>,
    sample_rate_hz: Option<u64>,
    sample_bit_depth: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Requirements {
    codec: Option<String>,
    sample_rate_hz: Option<u64>,
    sample_bit_depth: Option<u64>,
    min_sample_rate_hz: Option<u64>,
    min_sample_bit_depth: Option<u64>,
}

fn default_limit() -> usize {
    8
}

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn valid_name(text: &str) -> bool {
    !text.trim().is_empty() && text.chars().count() <= 160 && !text.chars().any(char::is_control)
}

fn release_id(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(i, byte)| match i {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

async fn fetch(url: reqwest::Url, cancel: &CancellationToken) -> Result<Value, &'static str> {
    let body = fetch_body(url, "application/json", cancel).await?;
    serde_json::from_slice(&body).map_err(|_| "invalid_catalog_response")
}

async fn fetch_body(
    url: reqwest::Url,
    accept: &str,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, &'static str> {
    request_body(url, accept, None, cancel).await
}

async fn request_body(
    url: reqwest::Url,
    accept: &str,
    form: Option<&[(&str, &str)]>,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, &'static str> {
    let musicbrainz = url.host_str() == Some("musicbrainz.org");
    let client = CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(USER_AGENT)
                .build()
        })
        .as_ref()
        .map_err(|_| "client_unavailable")?;
    let request = async {
        if musicbrainz {
            let mut gate = NEXT_REQUEST.lock().await;
            if let Some(next) = *gate {
                tokio::time::sleep_until(next).await;
            }
            *gate = Some(Instant::now() + Duration::from_secs(1));
        }
        let request = if let Some(form) = form {
            let mut encoded = url::form_urlencoded::Serializer::new(String::new());
            encoded.extend_pairs(form);
            client
                .post(url)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(encoded.finish())
        } else {
            client.get(url)
        };
        let mut response = request
            .header("Accept", accept)
            .send()
            .await
            .map_err(|_| "catalog_unavailable")?;
        match response.status().as_u16() {
            200 => {}
            404 => return Err("catalog_item_not_found"),
            429 | 503 => return Err("catalog_busy"),
            _ => return Err("catalog_http_error"),
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| "catalog_unavailable")? {
            if bytes.len() + chunk.len() > MAX_BODY {
                return Err("catalog_response_too_large");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("cancelled"),
        result = tokio::time::timeout(Duration::from_secs(14), request) =>
            result.unwrap_or(Err("catalog_timeout")),
    }
}

fn archive_identifier(id: &str) -> bool {
    (1..=100).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn archive_license(metadata: &Value) -> Option<reqwest::Url> {
    metadata["licenseurl"]
        .as_str()
        .and_then(|value| reqwest::Url::parse(value).ok())
        .filter(|url| {
            matches!(url.scheme(), "http" | "https")
                && matches!(
                    url.host_str(),
                    Some("creativecommons.org" | "www.creativecommons.org")
                )
                && url.username().is_empty()
                && url.password().is_none()
                && (url.path().starts_with("/licenses/")
                    || url.path().starts_with("/publicdomain/"))
        })
}

fn archive_item(data: &Value, id: &str) -> Result<Value, &'static str> {
    let metadata = &data["metadata"];
    if metadata["identifier"] != id || metadata["mediatype"] != "audio" {
        return Err("archive_audio_item_identity_mismatch");
    }
    let license =
        archive_license(metadata).ok_or("archive_item_has_no_recognized_license_claim")?;
    let filename = format!("{id}_archive.torrent");
    let files = data["files"].as_array().ok_or("invalid_archive_manifest")?;
    if !files.iter().any(|file| file["name"] == filename) {
        return Err("archive_torrent_not_listed");
    }
    Ok(
        json!({"state":"completed","source":"internet_archive","title":metadata["title"],
        "artist":metadata["creator"],"license_claim":license.as_str(),
        "source_url":format!("https://archive.org/details/{id}"),
        "reference":{"kind":"http","uri":format!("https://archive.org/download/{id}/{filename}"),
            "source_id":"internet_archive"},
        "cache_status":"not_checked","note":"The license is an item metadata claim. The archive torrent can include derivatives and documents."}),
    )
}

fn edition(release: &Value, include_tracks: bool) -> Option<Value> {
    let id = release["id"].as_str().filter(|id| release_id(id))?;
    let title = release["title"].as_str()?;
    let artists: String = release["artist-credit"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|credit| {
            [
                credit["name"].as_str().unwrap_or_default(),
                credit["joinphrase"].as_str().unwrap_or_default(),
            ]
        })
        .collect();
    let media: Vec<_> = release["media"].as_array().into_iter().flatten().take(32).map(|disc| {
        let mut medium = json!({"position":disc["position"],"format":disc["format"],
            "track_count":disc["track-count"],"title":disc["title"]});
        if include_tracks {
            medium["tracks"] = json!(disc["tracks"].as_array().into_iter().flatten().take(512)
                .map(|track| json!({"position":track["position"],"number":track["number"],
                    "title":track["title"].as_str().or_else(|| track["recording"]["title"].as_str()),
                    "recording_id":track["recording"]["id"],"length_ms":track["length"]}))
                .collect::<Vec<_>>());
        }
        medium
    }).collect();
    let labels: Vec<_> = release["label-info"].as_array().into_iter().flatten().take(20)
        .map(|entry| json!({"label":entry["label"]["name"],"catalog_number":entry["catalog-number"]}))
        .collect();
    Some(
        json!({"release_id":id,"release_group_id":release["release-group"]["id"],
        "title":title,"artist":artists,"date":release["date"],"country":release["country"],
        "status":release["status"],"barcode":release["barcode"],"disambiguation":release["disambiguation"],
        "media":media,"labels":labels,"source_url":format!("https://musicbrainz.org/release/{id}")}),
    )
}

fn quality(audio: Option<&Audio>, required: &Requirements) -> &'static str {
    let empty = Audio {
        codec: None,
        sample_rate_hz: None,
        sample_bit_depth: None,
    };
    let audio = audio.unwrap_or(&empty);
    let checks = [
        required.codec.as_ref().map(|codec| {
            audio
                .codec
                .as_ref()
                .map(|actual| actual.eq_ignore_ascii_case(codec))
        }),
        required
            .sample_rate_hz
            .map(|expected| audio.sample_rate_hz.map(|actual| actual == expected)),
        required
            .sample_bit_depth
            .map(|expected| audio.sample_bit_depth.map(|actual| actual == expected)),
        required
            .min_sample_rate_hz
            .map(|min| audio.sample_rate_hz.map(|actual| actual >= min)),
        required
            .min_sample_bit_depth
            .map(|min| audio.sample_bit_depth.map(|actual| actual >= min)),
    ];
    if checks.iter().any(|check| *check == Some(Some(false))) {
        "mismatch"
    } else if checks.iter().any(|check| *check == Some(None)) {
        "unknown"
    } else if checks.iter().any(Option::is_some) {
        "matches_supplied_audio_facts"
    } else {
        "not_requested"
    }
}

fn assess(
    files: Vec<File>,
    expected: Vec<u16>,
    tracks: Vec<Track>,
    required: Requirements,
) -> Result<Value, &'static str> {
    if files.len() > 10_000
        || expected.is_empty()
        || expected.len() > 32
        || expected.iter().any(|&n| n == 0 || n > 512)
        || expected.iter().map(|&n| usize::from(n)).sum::<usize>() > 512
        || tracks.len() > 512
        || required
            .codec
            .as_deref()
            .is_some_and(|codec| !valid_name(codec))
        || [required.sample_rate_hz, required.min_sample_rate_hz]
            .into_iter()
            .flatten()
            .any(|n| !(1..=768_000).contains(&n))
        || [required.sample_bit_depth, required.min_sample_bit_depth]
            .into_iter()
            .flatten()
            .any(|n| !(1..=64).contains(&n))
        || (required.sample_rate_hz.is_some() && required.min_sample_rate_hz.is_some())
        || (required.sample_bit_depth.is_some() && required.min_sample_bit_depth.is_some())
    {
        return Err("invalid_album_assessment");
    }
    let mut ids = BTreeMap::new();
    let mut cuesheets = 0;
    let mut rip_logs = 0;
    let mut unselected = BTreeSet::new();
    for file in &files {
        if file.path.len() > 4096
            || !valid_file_path(&file.path)
            || ids.insert(file.id, file).is_some()
        {
            return Err("invalid_file_catalog");
        }
        if file.size_bytes != 0 && media_kind(&file.path) == "audio" {
            unselected.insert(file.id);
        } else if file.size_bytes != 0
            && let Some((_, extension)) = file.path.rsplit_once('.')
        {
            cuesheets += usize::from(extension.eq_ignore_ascii_case("cue"));
            rip_logs += usize::from(extension.eq_ignore_ascii_case("log"));
        }
    }
    let audio_file_count = unselected.len();
    let mut positions = BTreeSet::new();
    let mut evidence = Vec::new();
    for track in tracks {
        let valid_position = track
            .disc
            .checked_sub(1)
            .and_then(|i| expected.get(usize::from(i)))
            .is_some_and(|&max| (1..=max).contains(&track.track));
        if !valid_position
            || !unselected.remove(&track.file_id)
            || !positions.insert((track.disc, track.track))
        {
            return Err("invalid_or_duplicate_track_selection");
        }
        evidence.push(json!({"file_id":track.file_id,"path":ids[&track.file_id].path,
            "disc":track.disc,"track":track.track,"quality":quality(track.audio.as_ref(), &required)}));
    }
    let mut missing = Vec::new();
    for (i, count) in expected.into_iter().enumerate() {
        let disc = i as u16 + 1;
        for track in 1..=count {
            if !positions.contains(&(disc, track)) {
                missing.push(json!({"disc":disc,"track":track}));
            }
        }
    }
    let coverage = if evidence.is_empty() {
        "unmapped"
    } else if missing.is_empty() {
        "all_positions_mapped"
    } else {
        "partial_mapping"
    };
    Ok(
        json!({"state":"completed","coverage":coverage,"audio_file_count":audio_file_count,
        "unselected_audio_file_ids":unselected,"unmapped_positions":missing,"selected_tracks":evidence,
        "cue_files":cuesheets,"rip_log_files":rip_logs,"master_provenance":"unknown",
        "evidence":"caller_mapped_catalog_positions_and_supplied_audio_facts",
        "note":"Position coverage does not verify edition identity, mastering or lossless provenance."}),
    )
}

fn valid_file_path(path: &str) -> bool {
    !path.trim().is_empty() && !path.chars().any(char::is_control)
}

async fn execute(request: Request, cancel: &CancellationToken) -> Result<Value, &'static str> {
    match request {
        Request::Search {
            artist,
            album,
            year,
            limit,
        } if valid_name(&artist)
            && valid_name(&album)
            && (1..=20).contains(&limit)
            && year.is_none_or(|year| (1850..=2100).contains(&year)) =>
        {
            let mut expression =
                format!("artist:{} AND release:{}", quoted(&artist), quoted(&album));
            if let Some(year) = year {
                expression.push_str(&format!(" AND date:{year}*"));
            }
            let url = reqwest::Url::parse_with_params(
                BASE,
                &[
                    ("query", expression.as_str()),
                    ("limit", &limit.to_string()),
                    ("fmt", "json"),
                ],
            )
            .map_err(|_| "invalid_musicbrainz_request")?;
            let response = fetch(url, cancel).await?;
            let releases = response["releases"]
                .as_array()
                .ok_or("invalid_musicbrainz_response")?;
            let rows: Vec<_> = releases
                .iter()
                .take(limit)
                .filter_map(|release| edition(release, false))
                .collect();
            Ok(
                json!({"state":"completed","source":"musicbrainz","total":response["count"],"releases":rows}),
            )
        }
        Request::Details { release_id: id } if release_id(&id) => {
            let url = reqwest::Url::parse_with_params(
                &format!("{BASE}/{id}"),
                &[
                    ("inc", "recordings+artist-credits+release-groups+labels"),
                    ("fmt", "json"),
                ],
            )
            .map_err(|_| "invalid_musicbrainz_request")?;
            let row = fetch(url, cancel).await?;
            if !row["id"]
                .as_str()
                .is_some_and(|actual| actual.eq_ignore_ascii_case(&id))
            {
                return Err("musicbrainz_identity_mismatch");
            }
            Ok(json!({"state":"completed","source":"musicbrainz",
                "release":edition(&row, true).ok_or("invalid_musicbrainz_response")?}))
        }
        Request::ArchiveItem { identifier } if archive_identifier(&identifier) => {
            let url = reqwest::Url::parse(&format!("https://archive.org/metadata/{identifier}"))
                .map_err(|_| "invalid_archive_request")?;
            archive_item(&fetch(url, cancel).await?, &identifier)
        }
        Request::Catalogs {
            arabic_only,
            genre,
            offset,
            limit,
        } if (1..=20).contains(&limit) && genre.as_deref().is_none_or(valid_name) => {
            catalog::list(arabic_only, genre.as_deref(), offset, limit)
        }
        Request::CatalogSearch {
            source_id,
            query,
            offset,
            limit,
        } if (1..=20).contains(&limit) && query.as_deref().is_none_or(valid_name) => {
            catalog::search(&source_id, query.as_deref(), offset, limit, cancel).await
        }
        Request::ArchiveFiles {
            identifier,
            source_id,
            file_name,
            limit,
        } if archive_identifier(&identifier) && (1..=20).contains(&limit) => {
            let url = reqwest::Url::parse(&format!("https://archive.org/metadata/{identifier}"))
                .map_err(|_| "invalid_archive_request")?;
            catalog::archive_files(
                &fetch(url, cancel).await?,
                &identifier,
                source_id.as_deref(),
                file_name.as_deref(),
                limit,
            )
        }
        Request::Assess {
            files,
            expected_tracks_per_disc,
            selected_tracks,
            requirements,
        } => assess(
            files,
            expected_tracks_per_disc,
            selected_tracks,
            requirements,
        ),
        _ => Err("invalid_music_release_request"),
    }
}

pub(crate) async fn call(value: Value, cancel: CancellationToken) -> Value {
    if cancel.is_cancelled() {
        return json!({"state":"cancelled"});
    }
    let result = match serde_json::from_value(value) {
        Ok(request) => execute(request, &cancel).await,
        Err(_) => Err("invalid_music_release_request"),
    };
    result.unwrap_or_else(|code| {
        if code == "cancelled" {
            json!({"state":"cancelled"})
        } else {
            json!({"state":"failed","error":{"code":code}})
        }
    })
}

pub(crate) fn schema() -> Value {
    json!({"type":"object","properties":{
        "action":{"type":"string","enum":["search","details","archive_item","catalogs","catalog_search","archive_files","assess"]},
        "artist":{"type":"string","maxLength":160},"album":{"type":"string","maxLength":160},
        "year":{"type":"integer","minimum":1850,"maximum":2100},"limit":{"type":"integer","minimum":1,"maximum":20},
        "release_id":{"type":"string","description":"Exact MusicBrainz release UUID, not release-group ID"},
        "identifier":{"type":"string","description":"Exact Internet Archive audio item identifier"},
        "source_id":{"type":"string","description":"Exact catalog ID returned by catalogs. Internet Archive collection IDs are also accepted."},
        "query":{"type":"string","maxLength":160,"description":"Artist, album or track words to search inside the selected catalog."},
        "arabic_only":{"type":"boolean","description":"Limit catalog listings to sources with documented Arabic coverage."},
        "genre":{"type":"string","description":"Optional catalog genre tag, such as traditional, classical, experimental or metal."},
        "offset":{"type":"integer","minimum":0},
        "file_name":{"type":"string","description":"Optional exact file name from the Archive item manifest."},
        "files":{"type":"array","maxItems":10000,"items":{"type":"object",
            "properties":{"id":{"type":"integer"},"path":{"type":"string"},"size_bytes":{"type":"integer"},
                "media_kind":{"type":"string"},"role":{"type":"object"}},"required":["id","path","size_bytes"],"additionalProperties":false}},
        "expected_tracks_per_disc":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"integer","minimum":1,"maximum":512}},
        "selected_tracks":{"type":"array","maxItems":512,"items":{"type":"object","properties":{
            "file_id":{"type":"integer"},"disc":{"type":"integer"},"track":{"type":"integer"},
            "audio":{"type":"object","properties":{"codec":{"type":"string"},"sample_rate_hz":{"type":"integer"},
                "sample_bit_depth":{"type":"integer","description":"Copy the value from the inspected audio stream."}},"additionalProperties":false}},
            "required":["file_id","disc","track"],"additionalProperties":false}},
        "requirements":{"type":"object","properties":{"codec":{"type":"string"},
            "sample_rate_hz":{"type":"integer","description":"Exact sample rate. Use the exact or minimum field for this property."},
            "sample_bit_depth":{"type":"integer","description":"Exact bit depth. Use the exact or minimum field for this property."},
            "min_sample_rate_hz":{"type":"integer"},"min_sample_bit_depth":{"type":"integer"}},"additionalProperties":false}},
        "required":["action"],"additionalProperties":false,
        "oneOf":[{"properties":{"action":{"const":"search"}},"required":["artist","album"]},
            {"properties":{"action":{"const":"details"}},"required":["release_id"]},
            {"properties":{"action":{"const":"archive_item"}},"required":["identifier"]},
            {"properties":{"action":{"const":"catalogs"}}},
            {"properties":{"action":{"const":"catalog_search"}},"required":["source_id"]},
            {"properties":{"action":{"const":"archive_files"}},"required":["identifier"]},
            {"properties":{"action":{"const":"assess"}},"required":["files","expected_tracks_per_disc"]}]})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cd_quality_uses_exact_values_and_keeps_missing_facts_unknown() {
        let cd = Requirements {
            codec: Some("flac".into()),
            sample_rate_hz: Some(44_100),
            sample_bit_depth: Some(16),
            ..Default::default()
        };
        let mut audio = Audio {
            codec: Some("flac".into()),
            sample_rate_hz: Some(96_000),
            sample_bit_depth: Some(24),
        };
        assert_eq!(quality(Some(&audio), &cd), "mismatch");
        audio.sample_rate_hz = Some(44_100);
        audio.sample_bit_depth = None;
        assert_eq!(quality(Some(&audio), &cd), "unknown");
        audio.sample_bit_depth = Some(16);
        assert_eq!(quality(Some(&audio), &cd), "matches_supplied_audio_facts");
        assert_eq!(quality(None, &Requirements::default()), "not_requested");
    }

    #[tokio::test]
    async fn album_assessment_keeps_unmapped_and_unprobed_evidence_distinct() {
        let input = json!({"action":"assess","expected_tracks_per_disc":[2,1],
            "files":[{"id":1,"path":"CD1/01.flac","size_bytes":22},
                {"id":2,"path":"CD1/02.flac","media_kind":"audio","size_bytes":24},
                {"id":3,"path":"Bonus/01.mp3","size_bytes":50},
                {"id":8,"path":"album.cue","size_bytes":8}],
            "selected_tracks":[{"file_id":1,"disc":1,"track":1,
                "audio":{"codec":"flac","sample_rate_hz":44100,"sample_bit_depth":16}},
                {"file_id":2,"disc":1,"track":2}],
            "requirements":{"codec":"flac","min_sample_rate_hz":44100,"min_sample_bit_depth":16}});
        let report = call(input.clone(), CancellationToken::new()).await;
        assert_eq!(report["coverage"], "partial_mapping");
        assert_eq!(report["unmapped_positions"], json!([{"disc":2,"track":1}]));
        assert_eq!(report["unselected_audio_file_ids"], json!([3]));
        assert_eq!(
            report["selected_tracks"][0]["quality"],
            "matches_supplied_audio_facts"
        );
        assert_eq!(report["selected_tracks"][1]["quality"], "unknown");
        assert_eq!(report["master_provenance"], "unknown");
        let mut duplicate = input;
        duplicate["selected_tracks"][1]["track"] = json!(1);
        assert_eq!(
            call(duplicate, CancellationToken::new()).await["error"]["code"],
            "invalid_or_duplicate_track_selection"
        );
    }

    #[test]
    fn distinct_editions_and_license_metadata_keep_their_own_identity() {
        let id = "3af7ec8c-3bf4-4e6d-9bb3-1885d22b2b6a";
        assert!(release_id(id));
        assert!(!release_id("../manifest.json"));
        let release = edition(&json!({"id":id,"title":"Album","date":"2008",
            "artist-credit":[{"name":"Artist"}],
            "media":[{"position":1,"track-count":1,"tracks":[{"position":1,"recording":{"title":"First"}}]}]}), true).unwrap();
        assert_eq!(release["media"][0]["tracks"][0]["title"], "First");
        assert_eq!(release["date"], "2008");
        let mut archive = json!({"metadata":{"identifier":"fixture","mediatype":"audio",
            "licenseurl":"https://creativecommons.org/licenses/by/4.0/"},
            "files":[{"name":"fixture_archive.torrent"}]});
        assert_eq!(
            archive_item(&archive, "fixture").unwrap()["reference"]["kind"],
            "http"
        );
        archive["metadata"]["licenseurl"] =
            json!("https://creativecommons.org.example.invalid/licenses/by/4.0/");
        assert!(archive_item(&archive, "fixture").is_err());
        assert!(!archive_identifier("../fixture"));
    }
}
