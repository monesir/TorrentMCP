//! Edition discovery and bounded inspection for ebooks.
mod catalog;
mod comparison;
mod inspection;
mod open_editions;

use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Format {
    Epub,
    Pdf,
    Audiobook,
}

impl Format {
    pub(crate) fn from_path(path: &str) -> Option<Self> {
        let name = path.rsplit(['/', '\\']).next()?;
        let (_, extension) = name.rsplit_once('.')?;
        if extension.eq_ignore_ascii_case("epub") {
            Some(Self::Epub)
        } else if extension.eq_ignore_ascii_case("pdf") {
            Some(Self::Pdf)
        } else if matches!(crate::torrent::media_kind(path), "audio") {
            Some(Self::Audiobook)
        } else {
            None
        }
    }

    pub(crate) fn is_ebook(path: &str) -> bool {
        matches!(Self::from_path(path), Some(Self::Epub | Self::Pdf))
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Epub => "epub",
            Self::Pdf => "pdf",
            Self::Audiobook => "audiobook",
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    CompareText {
        path: PathBuf,
        reference: comparison::Reference,
    },
    Search {
        title: String,
        author: Option<String>,
        #[serde(default)]
        title_aliases: Vec<String>,
        #[serde(default)]
        author_aliases: Vec<String>,
        language: Option<String>,
        #[serde(default)]
        source: SearchSource,
        #[serde(default = "limit")]
        limit: usize,
    },
    Edition {
        isbn: String,
    },
    Inspect {
        path: PathBuf,
    },
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SearchSource {
    #[default]
    OpenLibrary,
    Gutenberg,
    Librivox,
}

fn limit() -> usize {
    8
}

pub(crate) fn isbn13(raw: &str) -> Option<String> {
    if raw.len() > 64 {
        return None;
    }
    let mut isbn: Vec<_> = raw
        .bytes()
        .filter(|byte| !matches!(byte, b' ' | b'-'))
        .collect();
    match isbn.len() {
        10 => {
            let sum = isbn.iter().enumerate().try_fold(0, |sum, (i, &digit)| {
                let digit = match digit {
                    b'0'..=b'9' => u32::from(digit - b'0'),
                    b'X' | b'x' if i == 9 => 10,
                    _ => return None,
                };
                Some(sum + (10 - i as u32) * digit)
            })?;
            if sum % 11 != 0 {
                return None;
            }
            isbn.pop();
            isbn.splice(0..0, b"978".iter().copied());
            let check = (10 - isbn_sum(&isbn)? % 10) % 10;
            isbn.push(b'0' + check as u8);
        }
        13 => {
            if !(isbn.starts_with(b"978") || isbn.starts_with(b"979")) || isbn_sum(&isbn)? % 10 != 0
            {
                return None;
            }
        }
        _ => return None,
    }
    String::from_utf8(isbn).ok()
}

fn isbn_sum(digits: &[u8]) -> Option<u32> {
    digits
        .iter()
        .enumerate()
        .try_fold(0, |sum, (index, &digit)| {
            digit
                .is_ascii_digit()
                .then(|| sum + u32::from(digit - b'0') * if index % 2 == 0 { 1 } else { 3 })
        })
}

pub(crate) fn filename_isbns(path: &str) -> Vec<String> {
    static ISBN: OnceLock<regex::Regex> = OnceLock::new();
    let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
    let pattern = ISBN.get_or_init(|| {
        regex::Regex::new(
            r"(?i)\b(?:97[89][0-9]{10}|isbn(?:[- ](?:10|13))?[:._ -]+([0-9][0-9 -]{8,23}[0-9x]))\b",
        )
        .unwrap()
    });
    let mut values = Vec::new();
    for hit in pattern.captures_iter(name) {
        let raw = hit
            .get(1)
            .unwrap_or_else(|| hit.get(0).expect("matched ISBN"))
            .as_str();
        if let Some(isbn) = isbn13(raw)
            && !values.contains(&isbn)
        {
            values.push(isbn);
        }
    }
    values
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileFilter {
    formats: Vec<Format>,
    isbn: Option<String>,
}

impl FileFilter {
    pub(crate) fn parse(input: Value) -> Option<Self> {
        let mut filter: Self = serde_json::from_value(input).ok()?;
        if filter.formats.is_empty()
            || filter.formats.len() > 3
            || filter
                .formats
                .iter()
                .copied()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != filter.formats.len()
        {
            return None;
        }
        if let Some(raw) = filter.isbn.as_deref() {
            filter.isbn = Some(isbn13(raw)?);
        }
        Some(filter)
    }

    pub(crate) fn schema() -> Value {
        json!({"type":"object","properties":{
            "formats":{"type":"array","items":{"type":"string","enum":["epub","pdf","audiobook"]},
                "minItems":1,"maxItems":3,"uniqueItems":true},
            "isbn":{"type":"string","description":"Require a checksum-valid ISBN claim in the filename. Unknown and different claims are counted separately."}
        },"required":["formats"],"additionalProperties":false})
    }

    pub(crate) fn apply(&self, torrent: &Value, limit: usize) -> Value {
        let mut matching = 0;
        let mut unknown_isbn = 0;
        let mut different_isbn = 0;
        let mut files = Vec::new();
        for item in torrent["files"].as_array().into_iter().flatten() {
            let Some(path) = item["path"].as_str() else {
                continue;
            };
            let Some(format) =
                Format::from_path(path).filter(|format| self.formats.contains(format))
            else {
                continue;
            };
            if item["size_bytes"].as_u64() == Some(0) {
                continue;
            }
            let claims = filename_isbns(path);
            if self
                .isbn
                .as_ref()
                .is_some_and(|isbn| !claims.contains(isbn))
            {
                if claims.is_empty() {
                    unknown_isbn += 1;
                } else {
                    different_isbn += 1;
                }
                continue;
            }
            matching += 1;
            if files.len() < limit {
                let mut item = item.clone();
                item["book_format_claim"] = json!(format.name());
                if !claims.is_empty() {
                    item["filename_isbn_13"] = json!(claims);
                }
                files.push(item);
            }
        }
        json!({"files":files,"matching_files":matching,"files_omitted":matching-files.len(),
            "unknown_isbn_files":unknown_isbn,"different_isbn_files":different_isbn,
            "evidence":"filename_only"})
    }
}

pub(crate) async fn call(input: Value, cancel: CancellationToken) -> Value {
    let error = |code| json!({"state":if code=="cancelled" {"cancelled"} else {"failed"},"error":{"code":code}});
    let Ok(request) = serde_json::from_value(input) else {
        return error("invalid_book_request");
    };
    if cancel.is_cancelled() {
        return error("cancelled");
    }
    let result = match request {
        Request::Search {
            title,
            author,
            title_aliases,
            author_aliases,
            language,
            source,
            limit,
        } => match source {
            SearchSource::OpenLibrary => {
                catalog::search(
                    &title,
                    author.as_deref(),
                    &title_aliases,
                    &author_aliases,
                    language.as_deref(),
                    limit,
                    &cancel,
                )
                .await
            }
            SearchSource::Gutenberg | SearchSource::Librivox if language.is_some() => {
                Err("catalog_language_requires_open_library")
            }
            SearchSource::Gutenberg | SearchSource::Librivox
                if !title_aliases.is_empty() || !author_aliases.is_empty() =>
            {
                Err("catalog_aliases_require_open_library")
            }
            SearchSource::Gutenberg => {
                open_editions::gutenberg(&title, author.as_deref(), limit, &cancel).await
            }
            SearchSource::Librivox => {
                open_editions::librivox(&title, author.as_deref(), limit, &cancel).await
            }
        },
        Request::CompareText { path, reference } => {
            comparison::compare(path, reference, &cancel).await
        }
        Request::Edition { isbn } => match isbn13(&isbn) {
            Some(id) => catalog::edition(&id, &cancel).await,
            None => Err("invalid_isbn"),
        },
        Request::Inspect { path } => {
            let work = tokio::task::spawn_blocking(move || inspection::inspect(Path::new(&path)));
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err("cancelled"),
                result = work => result.unwrap_or(Err("inspection_unavailable")),
            }
        }
    };
    result.unwrap_or_else(error)
}

pub(crate) fn schema() -> Value {
    json!({"type":"object","properties":{
        "action":{"type":"string","enum":["search","edition","inspect","compare_text"]},
        "title":{"type":"string","maxLength":160},"author":{"type":"string","maxLength":160},
        "title_aliases":{"type":"array","maxItems":4,"items":{"type":"string","maxLength":160},
            "description":"Alternate titles in the same Open Library search."},
        "author_aliases":{"type":"array","maxItems":4,"items":{"type":"string","maxLength":160},
            "description":"Alternate author spellings in the same Open Library search."},
        "language":{"type":"string","pattern":"^[a-z]{3}$",
            "description":"Required edition language in Open Library, e.g. ara, eng or fre. Search with the original title when known."},
        "limit":{"type":"integer","minimum":1,"maximum":20,"default":8},
        "isbn":{"type":"string","maxLength":32},"path":{"type":"string"},
        "source":{"type":"string","enum":["open_library","gutenberg","librivox"],"default":"open_library"},
        "reference":{"oneOf":[
            {"type":"object","properties":{"kind":{"const":"local"},"path":{"type":"string"}},"required":["kind","path"],"additionalProperties":false},
            {"type":"object","properties":{"kind":{"const":"gutenberg"},"id":{"type":"integer","minimum":1,"maximum":4294967295u32}},"required":["kind","id"],"additionalProperties":false}
        ]}
    },"required":["action"],"oneOf":[
        {"properties":{"action":{"const":"search"}},"required":["title"]},
        {"properties":{"action":{"const":"edition"}},"required":["isbn"]},
        {"properties":{"action":{"const":"inspect"}},"required":["path"]},
        {"properties":{"action":{"const":"compare_text"}},"required":["path","reference"]}
    ],"additionalProperties":false})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_check_digits_and_distinguishes_formats() {
        assert_eq!(isbn13("0-14-143951-3").as_deref(), Some("9780141439518"));
        assert_eq!(isbn13("9780141439519"), None);
        assert_eq!(isbn13("1234567890128"), None);
        assert_eq!(
            filename_isbns("Shelf/Book.9780141439518.epub"),
            ["9780141439518"]
        );
        assert_eq!(Format::from_path("Book.EPUB"), Some(Format::Epub));
        assert_eq!(Format::from_path("Book.m4b"), Some(Format::Audiobook));
        assert_eq!(Format::from_path("Book.pdf.exe"), None);
    }

    #[test]
    fn filters_before_cap_and_distinguishes_missing_isbn_claims() {
        let filter = FileFilter::parse(json!({"formats":["epub"],"isbn":"9780141439518"})).unwrap();
        let result = filter.apply(
            &json!({"files":[
                {"id":0,"path":"unknown.epub","size_bytes":100},
                {"id":1,"path":"Edition-9780141439518.epub","size_bytes":40},
                {"id":2,"path":"Edition-9780141439518.pdf","size_bytes":40},
                {"id":3,"path":"Book-9780141439518-copy.epub","size_bytes":90},
                {"id":4,"path":"Book-9780141439518.pdf.exe","size_bytes":90}
            ]}),
            1,
        );
        assert_eq!(result["files"][0]["id"], 1);
        assert_eq!(result["unknown_isbn_files"], 1);
        assert_eq!(result["matching_files"], 2);
        assert_eq!(result["files_omitted"], 1);
    }
}
