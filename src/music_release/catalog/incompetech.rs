//! Public recording metadata and licensed MP3 downloads from Incompetech.
use crate::music_release::fetch;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tokio_util::sync::CancellationToken;
use url::Url;

pub(super) const ID: &str = "incompetech";
const ROOT: &str = "https://incompetech.com/music/royalty-free/";
const LICENSE: &str = "https://creativecommons.org/licenses/by/4.0/";

fn release(track: &Value, genres: &BTreeMap<String, &str>) -> Option<Value> {
    let title = track["title"].as_str()?;
    let file = track["filename"].as_str()?;
    let isrc = track["isrc"].as_str()?;
    if !file.to_ascii_lowercase().ends_with(".mp3")
        || file.contains(['/', '\\'])
        || file.chars().any(char::is_control)
        || isrc.len() != 12
        || !isrc.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return None;
    }
    let mut audio = Url::parse(ROOT).ok()?;
    audio
        .path_segments_mut()
        .ok()?
        .pop_if_empty()
        .push("mp3-royaltyfree")
        .push(file);
    let genre = track["genre"].as_str().and_then(|id| genres.get(id));
    Some(
        json!({"title":title,"identifier":isrc,"artist":"Kevin MacLeod","genre":genre,
        "duration":track["length"],"license_claim":LICENSE,
        "source_url":format!("{ROOT}index.html?isrc={isrc}"),
        "reference":{"kind":"https","uri":audio.as_str()}}),
    )
}

pub(super) async fn search(
    query: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    let pieces =
        Url::parse(&format!("{ROOT}pieces.json")).map_err(|_| "invalid_incompetech_request")?;
    let genre_index =
        Url::parse(&format!("{ROOT}genre.json")).map_err(|_| "invalid_incompetech_request")?;
    let (tracks, genres) = tokio::try_join!(fetch(pieces, cancel), fetch(genre_index, cancel))?;
    let genres: BTreeMap<_, _> = genres
        .as_array()
        .ok_or("invalid_incompetech_catalog")?
        .iter()
        .filter_map(|row| Some((row["id"].as_u64()?.to_string(), row["genre"].as_str()?)))
        .collect();
    let mut rows = Vec::new();
    let query = query.map(|query| query.trim().to_lowercase());
    for track in tracks.as_array().ok_or("invalid_incompetech_catalog")? {
        let fields = [
            track["title"].as_str(),
            track["isrc"].as_str(),
            track["instruments"].as_str(),
            track["description"].as_str(),
            track["genre"]
                .as_str()
                .and_then(|id| genres.get(id).copied()),
        ];
        if let Some(query) = &query
            && !fields
                .iter()
                .flatten()
                .any(|field| field.to_lowercase().contains(query))
        {
            continue;
        }
        if let Some(row) = release(track, &genres) {
            rows.push(row);
            if rows.len() > limit {
                break;
            }
        }
    }
    let truncated = rows.len() > limit;
    rows.truncate(limit);
    Ok(
        json!({"state":"completed","backend":"incompetech","source_id":ID,
        "truncated":truncated,"releases":rows}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incompetech_builds_only_mp3_links_on_the_published_media_path() {
        let mut item = json!({"title":"Desert City","filename":"Desert City.mp3",
             "genre":"25","isrc":"USUAN1100564"});
        let genres = BTreeMap::from([("25".into(), "World")]);
        let row = release(&item, &genres).unwrap();
        assert_eq!(row["genre"], "World");
        assert_eq!(
            row["reference"]["uri"],
            "https://incompetech.com/music/royalty-free/mp3-royaltyfree/Desert%20City.mp3"
        );
        item["filename"] = json!("../elsewhere.mp3");
        assert!(release(&item, &genres).is_none());
    }
}
