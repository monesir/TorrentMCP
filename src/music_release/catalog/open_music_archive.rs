//! Public-domain and licensed historical recordings from Open Music Archive.
use crate::music_release::{fetch_body, request_body};
use scraper::{Html, Selector};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;

pub(super) const ID: &str = "open-music-archive";
const HOST: &str = "www.openmusicarchive.org";
const GENRES: &[&str] = &["jazz", "blues", "folk", "country"];

fn tracks(html: &[u8], source: &Url) -> Result<Vec<Value>, &'static str> {
    let html = std::str::from_utf8(html).map_err(|_| "invalid_open_music_catalog")?;
    let doc = Html::parse_document(html);
    let links = Selector::parse("a[href]").map_err(|_| "invalid_open_music_catalog")?;
    let mut seen = std::collections::BTreeSet::new();
    Ok(doc
        .select(&links)
        .filter_map(|anchor| {
            if !anchor
                .text()
                .collect::<String>()
                .trim()
                .eq_ignore_ascii_case("Download MP3")
            {
                return None;
            }
            let url = source.join(anchor.attr("href")?).ok()?;
            if url.scheme() != "https"
                || url.host_str() != Some(HOST)
                || !url.path().starts_with("/audio/")
                || !url.path().to_ascii_lowercase().ends_with(".mp3")
                || url.query().is_some()
                || url.fragment().is_some()
                || url.password().is_some()
                || !url.username().is_empty()
                || !seen.insert(url.as_str().to_owned())
            {
                return None;
            }
            let title = url.path_segments()?.next_back()?.replace('_', " ");
            Some(
                json!({"title":title.trim_end_matches(".mp3"),"source_url":source.as_str(),
            "rights_info":"https://www.openmusicarchive.org/faq.php",
            "reference":{"kind":"https","uri":url.as_str()}}),
            )
        })
        .collect())
}

pub(super) async fn search(
    query: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    let query = query.unwrap_or("jazz").trim();
    let tag = query.to_ascii_lowercase();
    let mut result;
    if GENRES.contains(&tag.as_str()) {
        let url = Url::parse_with_params(
            "https://www.openmusicarchive.org/browse_tag.php",
            [("tag", tag)],
        )
        .map_err(|_| "invalid_open_music_request")?;
        result = tracks(&fetch_body(url.clone(), "text/html", cancel).await?, &url)?;
    } else {
        let url = Url::parse("https://www.openmusicarchive.org/search.php")
            .map_err(|_| "invalid_open_music_request")?;
        result = Vec::new();
        for field in ["SongTitle", "Artist"] {
            let form = [
                ("keyword", query),
                ("searchterm", field),
                ("Submit", "Search"),
            ];
            let body = request_body(url.clone(), "text/html", Some(&form), cancel).await?;
            result = tracks(&body, &url)?;
            if !result.is_empty() {
                break;
            }
        }
    }
    let total = result.len();
    result.truncate(limit);
    Ok(
        json!({"state":"completed","backend":"open_music_archive","source_id":ID,
        "truncated":total>limit,"releases":result}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_same_catalog_download_links() {
        let url = Url::parse("https://www.openmusicarchive.org/search.php").unwrap();
        let body = br#"<a href="audio/song.mp3">Download MP3</a>
          <a href="audio/song.mp3">Download MP3</a>
          <a href="browse_tag.php?tag=Download%20MP3">Download MP3</a>
          <a href="https://elsewhere.test/audio/foreign.mp3">Download MP3</a>"#;
        let rows = tracks(body, &url).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]["reference"]["uri"],
            "https://www.openmusicarchive.org/audio/song.mp3"
        );
    }
}
