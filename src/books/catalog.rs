use serde_json::{Value, json};
use std::{sync::OnceLock, time::Duration};
use tokio_util::sync::CancellationToken;

const HOST: &str = "openlibrary.org";
const MAX_BYTES: usize = 1024 * 1024;

pub(super) async fn search(
    title: &str,
    author: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    validate_query(title, author, limit)?;
    let mut url = endpoint("/search.json")?;
    url.query_pairs_mut()
        .append_pair("title", title.trim())
        .append_pair(
            "fields",
            "key,title,author_name,first_publish_year,edition_count,language",
        )
        .append_pair("limit", &limit.to_string());
    if let Some(author) = author {
        url.query_pairs_mut().append_pair("author", author.trim());
    }
    let body = fetch(url, cancel).await?;
    let works = body["docs"].as_array().ok_or("invalid_catalog_response")?
        .iter().take(limit).filter_map(|item| {
            let id = item["key"].as_str()?.strip_prefix("/works/")?;
            if !catalog_id(id, 'W') { return None; }
            Some(json!({"work_id":id,"title":label(&item["title"])?,
                "authors":labels(&item["author_name"], 16),"first_publish_year":item["first_publish_year"].as_u64(),
                "edition_count":item["edition_count"].as_u64(),"languages":labels(&item["language"], 24),
                "source_url":format!("https://{HOST}/works/{id}")}))
        }).collect::<Vec<_>>();
    Ok(json!({"state":"completed","source":"open_library","scope":"work","works":works}))
}

pub(super) async fn edition(isbn: &str, cancel: &CancellationToken) -> Result<Value, &'static str> {
    let body = fetch(endpoint(&format!("/isbn/{isbn}.json"))?, cancel).await?;
    let id = body["key"]
        .as_str()
        .and_then(|value| value.strip_prefix("/books/"))
        .filter(|id| catalog_id(id, 'M'))
        .ok_or("invalid_catalog_response")?;
    let isbns = labels(&body["isbn_13"], 24)
        .into_iter()
        .chain(labels(&body["isbn_10"], 24))
        .filter_map(super::isbn13)
        .collect::<std::collections::BTreeSet<_>>();
    if !isbns.contains(isbn) {
        return Err("catalog_isbn_mismatch");
    }
    let references = |field: &str| {
        body[field]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| label(&row["key"]))
            .take(24)
            .collect::<Vec<_>>()
    };
    Ok(
        json!({"state":"completed","source":"open_library","scope":"edition","edition":{
            "edition_id":id,"title":label(&body["title"]).ok_or("invalid_catalog_response")?,
            "isbn_13":isbns,"edition_name":label(&body["edition_name"]),"author_statement":label(&body["by_statement"]),
            "authors":references("authors"),"works":references("works"),"languages":references("languages"),
            "publish_date":label(&body["publish_date"]),"publishers":labels(&body["publishers"],24),
            "physical_format":label(&body["physical_format"]),"number_of_pages":body["number_of_pages"].as_u64(),
            "source_url":format!("https://{HOST}/books/{id}")
        }}),
    )
}

pub(super) fn validate_query(
    title: &str,
    author: Option<&str>,
    limit: usize,
) -> Result<(), &'static str> {
    let valid = |value: &str| {
        !value.trim().is_empty()
            && value.chars().count() <= 160
            && !value.chars().any(char::is_control)
    };
    if !valid(title) || author.is_some_and(|v| !valid(v)) || !(1..=20).contains(&limit) {
        return Err("invalid_catalog_query");
    }
    Ok(())
}

fn catalog_id(id: &str, suffix: char) -> bool {
    id.strip_prefix("OL")
        .and_then(|value| value.strip_suffix(suffix))
        .is_some_and(|digits| {
            (1..=16).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
        })
}

pub(super) fn label(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 1024 && !s.chars().any(char::is_control))
}

fn labels(value: &Value, max: usize) -> Vec<&str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(label)
        .take(max)
        .collect()
}

fn endpoint(path: &str) -> Result<url::Url, &'static str> {
    url::Url::parse(&format!("https://{HOST}{path}")).map_err(|_| "invalid_catalog_query")
}

async fn fetch(url: url::Url, cancel: &CancellationToken) -> Result<Value, &'static str> {
    let bytes = fetch_bytes(url, MAX_BYTES, cancel).await?;
    serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")
}

pub(super) async fn fetch_bytes(
    url: url::Url,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, &'static str> {
    let (status, bytes) = fetch_payload(url, limit, cancel).await?;
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err("book_not_found");
    }
    Ok(bytes)
}

pub(super) async fn fetch_payload(
    url: url::Url,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<(reqwest::StatusCode, Vec<u8>), &'static str> {
    static CLIENT: OnceLock<Result<reqwest::Client, reqwest::Error>> = OnceLock::new();
    let client = CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    let url = attempt.url();
                    if attempt.previous().len() < 3
                        && url.scheme() == "https"
                        && url.host_str()
                            == attempt
                                .previous()
                                .first()
                                .and_then(|previous| previous.host_str())
                        && url.port().is_none()
                        && url.username().is_empty()
                        && url.password().is_none()
                    {
                        attempt.follow()
                    } else {
                        attempt.stop()
                    }
                }))
                .user_agent("TorrentX/0.8.7 (book catalog lookup)")
                .build()
        })
        .as_ref()
        .map_err(|_| "catalog_client_unavailable")?;
    let request = async {
        let mut response = client.get(url).send().await.map_err(|error| {
            if error.is_timeout() {
                "catalog_timeout"
            } else {
                "catalog_unavailable"
            }
        })?;
        let status = response.status();
        match status.as_u16() {
            200 | 404 => {}
            429 => return Err("catalog_rate_limited"),
            _ => return Err("catalog_http_error"),
        }
        if response
            .content_length()
            .is_some_and(|size| size > limit as u64)
        {
            return Err("catalog_response_too_large");
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| "catalog_unavailable")? {
            if chunk.len() > limit - bytes.len() {
                return Err("catalog_response_too_large");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((status, bytes))
    };
    tokio::select! { biased; _ = cancel.cancelled() => Err("cancelled"), result = request => result }
}
