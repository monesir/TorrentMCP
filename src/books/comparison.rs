use super::{Format, catalog, inspection, open_editions};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{Cursor, Read, Seek},
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;
use unicode_normalization::UnicodeNormalization;

const MAX_TEXT_BYTES: usize = 16 * 1024 * 1024;
const MAX_MEMBER_BYTES: usize = 2 * 1024 * 1024;
const MAX_SPINE_ITEMS: usize = 1024;
const OPF: &str = "http://www.idpf.org/2007/opf";

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Reference {
    Local { path: PathBuf },
    Gutenberg { id: u32 },
}

struct Text {
    body: String,
    spine_items: Option<usize>,
}

pub(super) async fn compare(
    path: PathBuf,
    reference: Reference,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    let download = match &reference {
        Reference::Gutenberg { id } if *id > 0 => {
            let url = open_editions::gutenberg_epub(*id, cancel).await?;
            let bytes =
                catalog::fetch_bytes(url.clone(), inspection::MAX_EPUB_BYTES as usize, cancel)
                    .await?;
            Some((bytes, url))
        }
        Reference::Gutenberg { .. } => return Err("invalid_gutenberg_id"),
        Reference::Local { .. } => None,
    };
    let work_cancel = cancel.clone();
    let work = tokio::task::spawn_blocking(move || {
        let candidate = local_epub(&path, &work_cancel)?;
        let (reference, provenance) = match reference {
            Reference::Local { path } => (
                local_text(&path, &work_cancel)?,
                json!({"kind":"local","path":path}),
            ),
            Reference::Gutenberg { id } => {
                let (bytes, url) = download.ok_or("book_reference_unavailable")?;
                (
                    epub_text(Cursor::new(bytes), &work_cancel)?,
                    json!({"kind":"gutenberg","id":id,"source_url":url.as_str()}),
                )
            }
        };
        if work_cancel.is_cancelled() {
            return Err("cancelled");
        }
        let mut result = compare_text(candidate, reference, provenance)?;
        result["candidate_path"] = json!(path);
        Ok(result)
    });
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("cancelled"),
        result = work => result.unwrap_or(Err("book_comparison_unavailable")),
    }
}

fn local_epub(path: &Path, cancel: &CancellationToken) -> Result<Text, &'static str> {
    if path.to_str().and_then(Format::from_path) != Some(Format::Epub) {
        return Err("comparison_requires_epub");
    }
    let (file, size) = inspection::open_local(path)?;
    if size > inspection::MAX_EPUB_BYTES {
        return Err("epub_size_limit");
    }
    epub_text(file, cancel)
}

fn local_text(path: &Path, cancel: &CancellationToken) -> Result<Text, &'static str> {
    if !path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
    {
        return local_epub(path, cancel);
    }
    let (file, size) = inspection::open_local(path)?;
    if size > MAX_TEXT_BYTES as u64 {
        return Err("book_text_limit");
    }
    let mut body = String::new();
    file.take(MAX_TEXT_BYTES as u64 + 1)
        .read_to_string(&mut body)
        .map_err(|_| "invalid_reference_text")?;
    if body.len() > MAX_TEXT_BYTES {
        return Err("book_text_limit");
    }
    Ok(Text {
        body,
        spine_items: None,
    })
}

fn epub_text(reader: impl Read + Seek, cancel: &CancellationToken) -> Result<Text, &'static str> {
    let mut archive = zip::ZipArchive::new(reader).map_err(|_| "invalid_epub_structure")?;
    let (package_path, package) = inspection::package_source(&mut archive)?;
    let doc = roxmltree::Document::parse(&package).map_err(|_| "invalid_epub_metadata")?;
    let root = doc.root_element();
    if !root.has_tag_name((OPF, "package")) {
        return Err("invalid_epub_structure");
    }
    let manifest = root
        .children()
        .find(|node| node.has_tag_name((OPF, "manifest")))
        .ok_or("invalid_epub_structure")?;
    let spine = root
        .children()
        .find(|node| node.has_tag_name((OPF, "spine")))
        .ok_or("invalid_epub_structure")?;
    let mut manifest_by_id = HashMap::new();
    for item in manifest
        .children()
        .filter(|node| node.has_tag_name((OPF, "item")))
    {
        let id = item.attribute("id").ok_or("invalid_epub_structure")?;
        if manifest_by_id.insert(id, item).is_some() {
            return Err("invalid_epub_structure");
        }
    }
    let mut body = String::new();
    let mut budget = MAX_TEXT_BYTES;
    let mut count = 0;
    for item in spine.children().filter(|node| {
        node.has_tag_name((OPF, "itemref")) && node.attribute("linear") != Some("no")
    }) {
        if cancel.is_cancelled() {
            return Err("cancelled");
        }
        let entry = item
            .attribute("idref")
            .and_then(|id| manifest_by_id.get(id))
            .ok_or("invalid_epub_structure")?;
        if count >= MAX_SPINE_ITEMS || budget == 0 {
            return Err("book_text_limit");
        }
        count += 1;
        let name = member_path(
            &package_path,
            entry.attribute("href").ok_or("invalid_epub_structure")?,
        )?;
        let media_type = entry.attribute("media-type");
        if !matches!(
            media_type,
            Some("application/xhtml+xml" | "text/html" | "image/svg+xml")
        ) {
            return Err("unsupported_epub_spine_item");
        }
        let markup =
            inspection::read_member(&mut archive, &name, budget.min(MAX_MEMBER_BYTES) as u64)?;
        budget -= markup.len();
        let parsed = scraper::Html::parse_document(&markup);
        let root = parsed.root_element();
        let document_body = root
            .children()
            .find(|node| {
                node.value()
                    .as_element()
                    .is_some_and(|el| el.name() == "body")
            })
            .ok_or("invalid_epub_content")?;
        let mut visit = vec![(document_body, false)];
        while let Some((node, closing)) = visit.pop() {
            use scraper::node::Node;
            match node.value() {
                Node::Text(text) => body.push_str(text),
                Node::Element(element) => {
                    if element.attr("hidden").is_some()
                        || element.attr("aria-hidden") == Some("true")
                        || matches!(element.name(), "script" | "style" | "template")
                    {
                        continue;
                    }
                    let block = matches!(
                        element.name(),
                        "br" | "p"
                            | "div"
                            | "section"
                            | "article"
                            | "header"
                            | "footer"
                            | "li"
                            | "td"
                            | "th"
                            | "blockquote"
                            | "pre"
                            | "h1"
                            | "h2"
                            | "h3"
                            | "h4"
                            | "h5"
                            | "h6"
                            | "figcaption"
                            | "text"
                            | "tspan"
                    );
                    if block {
                        body.push(' ');
                    }
                    if !closing {
                        if block {
                            visit.push((node, true));
                        }
                        visit.extend(node.children().rev().map(|child| (child, false)));
                    }
                }
                _ => {}
            }
        }
        body.push(' ');
    }
    Ok(Text {
        body,
        spine_items: Some(count),
    })
}

pub(super) fn member_path(package: &str, href: &str) -> Result<String, &'static str> {
    let href = href.split('#').next().unwrap_or_default();
    let href = percent_encoding::percent_decode_str(href)
        .decode_utf8()
        .map_err(|_| "invalid_epub_href")?;
    if href.is_empty() || href.starts_with('/') || href.contains('?') {
        return Err("invalid_epub_href");
    }
    let mut parts = package
        .rsplit_once('/')
        .map(|(parent, _)| parent.split('/').collect::<Vec<_>>())
        .unwrap_or_default();
    for component in href.split('/') {
        match component {
            "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err("invalid_epub_href");
                }
            }
            value if crate::torrent::safe_components(value) => parts.push(value),
            _ => return Err("invalid_epub_href"),
        }
    }
    let path = parts.join("/");
    crate::torrent::safe_components(&path)
        .then_some(path)
        .ok_or("invalid_epub_href")
}

fn normalize(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut space = false;
    for ch in text.trim_start_matches('\u{feff}').nfc() {
        let ch = match ch {
            '\u{ad}' => continue,
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201c}' | '\u{201d}' => '"',
            ch if ch.is_whitespace() => {
                space = !result.is_empty();
                continue;
            }
            ch => ch,
        };
        if space {
            result.push(' ');
            space = false;
        }
        result.push(ch);
    }
    result
}

fn compare_text(
    candidate: Text,
    reference: Text,
    provenance: Value,
) -> Result<Value, &'static str> {
    let candidate_text = normalize(&candidate.body);
    let reference_text = normalize(&reference.body);
    if candidate_text.is_empty() || reference_text.is_empty() {
        return Err("empty_book_text");
    }
    let candidate_tokens = candidate_text.split(' ').count();
    let reference_tokens = reference_text.split(' ').count();
    let prefix = candidate_text
        .split(' ')
        .zip(reference_text.split(' '))
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = candidate_text
        .rsplit(' ')
        .take(candidate_tokens - prefix)
        .zip(reference_text.rsplit(' ').take(reference_tokens - prefix))
        .take_while(|(a, b)| a == b)
        .count();
    let contains = |text: &str, other: &str| {
        text.match_indices(other).any(|(at, _)| {
            let end = at + other.len();
            (at == 0 || text.as_bytes()[at - 1] == b' ')
                && (end == text.len() || text.as_bytes()[end] == b' ')
        })
    };
    let verdict = if candidate_text == reference_text {
        "same_normalized_text"
    } else if contains(&candidate_text, &reference_text) {
        "candidate_contains_reference"
    } else if contains(&reference_text, &candidate_text) {
        "reference_contains_candidate"
    } else {
        "text_differs"
    };
    Ok(json!({"state":"completed","verdict":verdict,
        "basis":"linear_spine_text_nfc_whitespace_and_quotes",
        "reference":provenance,"candidate_tokens":candidate_tokens,"reference_tokens":reference_tokens,
        "candidate_text_sha256":format!("{:x}", Sha256::digest(candidate_text.as_bytes())),
        "reference_text_sha256":format!("{:x}", Sha256::digest(reference_text.as_bytes())),
        "common_prefix_tokens":prefix,"common_suffix_tokens":suffix,
        "first_differing_token":(verdict != "same_normalized_text").then_some(prefix + 1),
        "candidate_spine_items":candidate.spine_items,"reference_spine_items":reference.spine_items}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verify(candidate: &str, reference: &str) -> Value {
        let text = |value: &str| Text {
            body: value.to_owned(),
            spine_items: None,
        };
        compare_text(text(candidate), text(reference), Value::Null).unwrap()
    }

    #[test]
    fn compares_with_conservative_normalization_and_token_boundaries() {
        assert_eq!(
            verify("قال: “أهلاً”", "قال:   \"أهلاً\"")["verdict"],
            "same_normalized_text"
        );
        assert_eq!(
            verify("front text in order back", "text in order")["verdict"],
            "candidate_contains_reference"
        );
        assert_eq!(
            verify("text in order", "front text in order back")["verdict"],
            "reference_contains_candidate"
        );
        assert_eq!(
            verify("one old ending", "one new ending")["common_suffix_tokens"],
            1
        );
        assert_eq!(verify("apple", "pineapple")["verdict"], "text_differs");
        assert_eq!(verify("one", "one two")["first_differing_token"], 2);
    }

    #[test]
    fn resolves_only_safe_archive_relative_paths() {
        assert_eq!(
            member_path("OPS/book.opf", "../chapters/one%202.xhtml#p").unwrap(),
            "chapters/one 2.xhtml"
        );
        for href in ["../../escape", "%2Fetc", "https://remote/a", "x%5cy", "x?q"] {
            assert_eq!(member_path("OPS/book.opf", href), Err("invalid_epub_href"));
        }
    }
}
