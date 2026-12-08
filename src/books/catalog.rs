use serde_json::{Value, json};
use std::{sync::OnceLock, time::Duration};
use tokio_util::sync::CancellationToken;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

const HOST: &str = "openlibrary.org";
const MAX_BYTES: usize = 1024 * 1024;

pub(super) async fn search(
    title: &str,
    author: Option<&str>,
    title_aliases: &[String],
    author_aliases: &[String],
    language: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    validate_query(title, author, limit)?;
    if let Some(code) = language {
        validate_language(code)?;
    }
    let titles = variants(Some(title), title_aliases)?;
    let authors = variants(author, author_aliases)?;
    let mut query = lookup_query(&titles, &authors);
    let mut fields = "key,title,author_name,first_publish_year,edition_count,language".to_owned();
    if let Some(code) = language {
        query = format!("({query}) AND language:{code}");
        fields.push_str(",editions,editions.key,editions.title,editions.language");
    }
    let mut url = endpoint("/search.json")?;
    url.query_pairs_mut()
        .append_pair("q", &query)
        .append_pair("fields", &fields)
        .append_pair("limit", &limit.to_string());
    let body = fetch(url, cancel).await?;
    work_results(&body, &authors, language)
}

pub(super) fn validate_language(code: &str) -> Result<(), &'static str> {
    if code.len() == 3 && code.bytes().all(|c| c.is_ascii_lowercase()) {
        Ok(())
    } else {
        Err("invalid_catalog_language")
    }
}

pub(super) fn variants<'a>(
    primary: Option<&'a str>,
    aliases: &'a [String],
) -> Result<Vec<&'a str>, &'static str> {
    if aliases.len() > 4 || aliases.iter().any(|alias| !valid_query_term(alias)) {
        return Err("invalid_catalog_aliases");
    }
    let mut variants = Vec::new();
    for name in primary
        .into_iter()
        .chain(aliases.iter().map(String::as_str))
        .map(str::trim)
    {
        if !variants.contains(&name) {
            variants.push(name);
        }
    }
    Ok(variants)
}

fn lookup_query(titles: &[&str], authors: &[&str]) -> String {
    let clause = |field, variants: &[&str]| {
        let phrases = variants
            .iter()
            .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
            .collect::<Vec<_>>()
            .join(" OR ");
        format!("{field}:({phrases})")
    };
    let title = clause("title", titles);
    if authors.is_empty() {
        title
    } else {
        let author = clause("author", authors);
        // Keep the title branch so localized bylines cannot hide a known work.
        format!("({title} AND {author}) OR {title}")
    }
}

fn normalized_name(name: &str) -> String {
    let text = name
        .nfd()
        .filter(|ch| !is_combining_mark(*ch))
        .flat_map(char::to_lowercase)
        .map(|ch| if ch.is_alphanumeric() { ch } else { ' ' })
        .collect::<String>();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn work_results(
    body: &Value,
    authors: &[&str],
    language: Option<&str>,
) -> Result<Value, &'static str> {
    let requested_authors = authors
        .iter()
        .map(|name| normalized_name(name))
        .collect::<Vec<_>>();
    let mut works = body["docs"].as_array().ok_or("invalid_catalog_response")?
        .iter().filter_map(|item| {
            let key = item["key"].as_str()?;
            let id = key.strip_prefix("/works/").unwrap_or(key);
            if !catalog_id(id, 'W') { return None; }
            let byline = labels(&item["author_name"], 16);
            let author_match = if requested_authors.is_empty() {
                "not_requested"
            } else if byline.iter().any(|name| requested_authors.contains(&normalized_name(name))) {
                "matched"
            } else {
                "unverified"
            };
            let mut work = json!({"work_id":id,"title":label(&item["title"])?, "authors":byline,
                "author_match":author_match,"first_publish_year":item["first_publish_year"].as_u64(),
                "edition_count":item["edition_count"].as_u64(),"languages":labels(&item["language"], 24),
                "source_url":format!("https://{HOST}/works/{id}")});
            if let Some(code) = language {
                work["matching_editions"] = matching_editions(&item["editions"], code);
            }
            Some(work)
        }).collect::<Vec<_>>();
    works.sort_by_key(|work| work["author_match"] != "matched");
    let mut report =
        json!({"state":"completed","source":"open_library","scope":"work","works":works});
    if let Some(code) = language {
        report["requested_language"] = json!(code);
    }
    Ok(report)
}

fn matching_editions(editions: &Value, language: &str) -> Value {
    Value::Array(
        editions["docs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|edition| {
                let id = edition["key"].as_str()?.strip_prefix("/books/")?;
                let languages = labels(&edition["language"], 24);
                if !catalog_id(id, 'M') || !languages.contains(&language) {
                    return None;
                }
                Some(json!({"edition_id":id,"title":label(&edition["title"])?,
            "languages":languages,"source_url":format!("https://{HOST}/books/{id}")}))
            })
            .take(8)
            .collect(),
    )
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
    if !valid_query_term(title)
        || author.is_some_and(|v| !valid_query_term(v))
        || !(1..=20).contains(&limit)
    {
        return Err("invalid_catalog_query");
    }
    Ok(())
}

fn valid_query_term(value: &str) -> bool {
    !value.trim().is_empty() && value.chars().count() <= 160 && !value.chars().any(char::is_control)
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
        let wikimedia = matches!(
            url.host_str(),
            Some("ar.wikisource.org" | "www.wikidata.org")
        );
        let mut request = client.get(url);
        if wikimedia {
            request = request.header(
                reqwest::header::USER_AGENT,
                "TorrentX/0.8.7 (https://github.com/monesir/TorrentMCP; catalog lookup)",
            );
        }
        let mut response = request.send().await.map_err(|error| {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combines_aliases_with_title_fallback_and_quotes_literals() {
        assert_eq!(
            lookup_query(&["الأيام", "Al Ayyam"], &["Taha Husayn"]),
            r#"(title:("الأيام" OR "Al Ayyam") AND author:("Taha Husayn")) OR title:("الأيام" OR "Al Ayyam")"#
        );
        assert_eq!(
            lookup_query(&[r#"A "quote" \ B"#], &[]),
            r#"title:("A \"quote\" \\ B")"#
        );
    }

    #[test]
    fn places_known_author_spellings_first_and_labels_title_only_results() {
        let reply = json!({"docs":[
            {"key":"/works/OL1W","title":"الأيام","author_name":["Other Author"]},
            {"key":"/works/OL2W","title":"الأيام","author_name":["Ṭāhā Ḥusayn"],"language":["ara"]}
        ]});
        let result = work_results(&reply, &["طه حسين", "Taha Husayn"], None).unwrap();
        assert_eq!(result["works"][0]["work_id"], "OL2W");
        assert_eq!(result["works"][0]["author_match"], "matched");
        assert_eq!(result["works"][1]["author_match"], "unverified");
        let fallback = work_results(&reply, &["طه حسين"], None).unwrap();
        assert_eq!(fallback["works"][1]["work_id"], "OL2W");
        assert_eq!(fallback["works"][1]["author_match"], "unverified");
    }
    #[test]
    fn reports_only_editions_with_evidence_of_the_requested_language() {
        let body = json!({"docs":[{"key":"/works/OL1W","title":"The Little Prince","editions":{"docs":[
            {"key":"/books/OL1M","title":"The Little Prince","language":["eng"]},
            {"key":"/books/OL2M","title":"الأمير الصغير","language":["ara"]},
            {"key":"/books/OL3M","title":"Unspecified edition"}
        ]}}]});
        let result = work_results(&body, &[], Some("ara")).unwrap();
        assert_eq!(result["requested_language"], "ara");
        let editions = result["works"][0]["matching_editions"].as_array().unwrap();
        assert_eq!(editions.len(), 1);
        assert_eq!(editions[0]["edition_id"], "OL2M");
    }
}
