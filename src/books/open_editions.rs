use super::catalog::{fetch_bytes, fetch_payload, label, validate_query};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;

const GUTENBERG: &str = "https://www.gutenberg.org";
const LIBRIVOX: &str = "https://librivox.org";
const MAX_FEED_BYTES: usize = 1024 * 1024;
const ATOM: &str = "http://www.w3.org/2005/Atom";

pub(super) async fn gutenberg(
    title: &str,
    author: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    validate_query(title, author, limit)?;
    let query = [Some(title), author]
        .into_iter()
        .flatten()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    let mut url = Url::parse(&format!("{GUTENBERG}/ebooks/search.opds/")).expect("fixed URL");
    url.query_pairs_mut().append_pair("query", &query);
    let bytes = fetch_bytes(url, MAX_FEED_BYTES, cancel).await?;
    gutenberg_results(&bytes, limit)
}

fn gutenberg_results(bytes: &[u8], limit: usize) -> Result<Value, &'static str> {
    let text = std::str::from_utf8(bytes).map_err(|_| "invalid_catalog_response")?;
    let doc = roxmltree::Document::parse(text).map_err(|_| "invalid_catalog_response")?;
    let feed = doc.root_element();
    if !feed.has_tag_name((ATOM, "feed")) {
        return Err("invalid_catalog_response");
    }
    let releases = feed
        .children()
        .filter(|entry| entry.has_tag_name((ATOM, "entry")))
        .filter_map(|entry| {
            let field = |tag| {
                entry
                    .children()
                    .find(|node| node.has_tag_name((ATOM, tag)))
                    .and_then(|node| node.text())
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 1024)
            };
            let id = field("id")?
                .strip_prefix("https://www.gutenberg.org/ebooks/")?
                .strip_suffix(".opds")?
                .parse::<u32>()
                .ok()
                .filter(|id| *id > 0)?;
            Some(json!({
                "id":id,"title":field("title")?,"byline":field("content"),
                "source_url":format!("{GUTENBERG}/ebooks/{id}"),
                "text_reference":{"kind":"gutenberg","id":id}
            }))
        })
        .take(limit)
        .collect::<Vec<_>>();
    Ok(
        json!({"state":"completed","source":"gutenberg","scope":"ebook_release","releases":releases}),
    )
}

pub(super) async fn gutenberg_epub(
    id: u32,
    cancel: &CancellationToken,
) -> Result<Url, &'static str> {
    let feed = Url::parse(&format!("{GUTENBERG}/ebooks/{id}.opds")).expect("fixed numeric URL");
    let bytes = fetch_bytes(feed, MAX_FEED_BYTES, cancel).await?;
    let xml = std::str::from_utf8(&bytes).map_err(|_| "invalid_catalog_response")?;
    let doc = roxmltree::Document::parse(xml).map_err(|_| "invalid_catalog_response")?;
    let prefix = format!("{GUTENBERG}/ebooks/{id}.epub");
    let max = super::inspection::MAX_EPUB_BYTES;
    let best = doc
        .descendants()
        .filter(|node| {
            node.has_tag_name((ATOM, "link"))
                && node.attribute("type") == Some("application/epub+zip")
                && node.attribute("rel") == Some("http://opds-spec.org/acquisition")
        })
        .filter_map(|link| {
            let href = link.attribute("href")?;
            let suffix = href.strip_prefix(&prefix)?;
            if !matches!(suffix, ".images" | ".noimages" | "3.images" | "3.noimages") {
                return None;
            }
            let size = link
                .attribute("length")
                .and_then(|value| value.parse::<u64>().ok());
            if size.is_some_and(|size| size > max) {
                return None;
            }
            Some((size.unwrap_or(max), href))
        })
        .min_by_key(|(size, _)| *size)
        .ok_or("gutenberg_epub_unavailable")?;
    Url::parse(best.1).map_err(|_| "invalid_catalog_response")
}

pub(super) async fn librivox(
    title: &str,
    author: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    validate_query(title, author, limit)?;
    // Author matching in the upstream feed is against surnames. Match the
    // requested name against the returned first and last names instead.
    let mut url = Url::parse(&format!("{LIBRIVOX}/api/feed/audiobooks/")).expect("fixed URL");
    url.query_pairs_mut().append_pair("title", title.trim())
        .append_pair("format", "json").append_pair("limit", "50")
        .append_pair("fields", "{id,title,language,totaltimesecs,num_sections,url_librivox,url_zip_file,url_text_source,authors}");
    let (status, bytes) = fetch_payload(url, MAX_FEED_BYTES, cancel).await?;
    if status == reqwest::StatusCode::NOT_FOUND {
        return librivox_missing(&bytes);
    }
    librivox_results(&bytes, author, limit)
}

fn librivox_missing(bytes: &[u8]) -> Result<Value, &'static str> {
    let body: Value = serde_json::from_slice(bytes).map_err(|_| "catalog_http_error")?;
    if body["error"] != "Audiobooks could not be found" {
        return Err("catalog_http_error");
    }
    Ok(librivox_report(Vec::new(), 0))
}

fn librivox_results(
    bytes: &[u8],
    author: Option<&str>,
    limit: usize,
) -> Result<Value, &'static str> {
    let body: Value = serde_json::from_slice(bytes).map_err(|_| "invalid_catalog_response")?;
    let rows = body["books"].as_array().ok_or("invalid_catalog_response")?;
    let author = author.map(name_parts);
    let releases = rows.iter().filter_map(|row| {
        let source_url = https_link(&row["url_librivox"], Some("librivox.org"))?;
        let authors = row["authors"].as_array().into_iter().flatten().take(24)
            .map(|person| [label(&person["first_name"]), label(&person["last_name"])]
                .into_iter().flatten().collect::<Vec<_>>().join(" "))
            .filter(|name| !name.is_empty()).collect::<Vec<_>>();
        if let Some(wanted) = &author {
            if wanted.is_empty() || !authors.iter().any(|name| {
                let parts = name_parts(name);
                wanted.iter().all(|word| parts.contains(word))
            }) {
                return None;
            }
        }
        Some(json!({"id":number(&row["id"])?,"title":label(&row["title"])?,
            "authors":authors,"language":label(&row["language"]),"sections":number(&row["num_sections"]),
            "duration_seconds":number(&row["totaltimesecs"]).filter(|seconds| *seconds > 0),
            "source_url":source_url,"audio_zip_url":https_link(&row["url_zip_file"], Some("archive.org")),
            "text_source_url":https_link(&row["url_text_source"], None)}))
    }).take(limit).collect::<Vec<_>>();
    Ok(librivox_report(releases, rows.len()))
}

fn librivox_report(releases: Vec<Value>, scanned_records: usize) -> Value {
    json!({"state":"completed","source":"librivox","scope":"audiobook_recording",
        "releases":releases,"scanned_records":scanned_records,"record_scan_limit":50})
}

fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn name_parts(value: &str) -> Vec<String> {
    value
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn https_link(value: &Value, host: Option<&str>) -> Option<String> {
    let mut url = Url::parse(label(value)?).ok()?;
    let hostname = url.host_str()?;
    if host.is_some_and(|expected| hostname != expected && hostname != format!("www.{expected}"))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    match url.scheme() {
        "https" => {}
        // LibriVox historically publishes HTTP links for its own catalog and
        // Internet Archive. Both origins support HTTPS.
        "http" if host.is_some() => url.set_scheme("https").ok()?,
        _ => return None,
    }
    Some(url.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_no_audiobook_matches_from_http_errors() {
        let empty = librivox_missing(br#"{"error":"Audiobooks could not be found"}"#).unwrap();
        assert_eq!(empty["releases"], json!([]));
        assert_eq!(
            librivox_missing(b"404 Not Found"),
            Err("catalog_http_error")
        );
    }

    #[test]
    fn searches_open_editions_with_source_evidence() {
        let gutenberg = br#"<feed xmlns="http://www.w3.org/2005/Atom"><entry>
          <id>https://www.gutenberg.org/ebooks/1342.opds</id><title>Pride and Prejudice</title>
          <content type="text">Jane Austen</content></entry></feed>"#;
        let results = gutenberg_results(gutenberg, 1).unwrap();
        assert_eq!(
            results["releases"][0]["text_reference"],
            json!({"kind":"gutenberg","id":1342})
        );
        let librivox = br#"{"books":[{"id":"253","title":"Pride and Prejudice",
            "url_librivox":"http://librivox.org/pride-and-prejudice/","totaltimesecs":47204,
            "url_zip_file":"https://archive.org/compress/pride","authors":[{"first_name":"Jane","last_name":"Austen"}]},
            {"id":"2","title":"Pride and Prejudice","url_librivox":"https://librivox.org/second/",
             "authors":[{"first_name":"Other","last_name":"Author"}]}]}"#;
        let results = librivox_results(librivox, Some("Austen, Jane"), 10).unwrap();
        assert_eq!(results["releases"].as_array().unwrap().len(), 1);
        assert_eq!(results["releases"][0]["duration_seconds"], 47204);
        assert_eq!(
            results["releases"][0]["source_url"],
            "https://librivox.org/pride-and-prejudice/"
        );
    }
}
