//! Registry and catalog drivers for Arabic books, articles, and audiobooks.
use super::catalog::{fetch_bytes, fetch_payload, label, validate_query};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    sync::OnceLock,
};
use tokio_util::sync::CancellationToken;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use url::Url;

const MAX_API_BYTES: usize = 2 * 1024 * 1024;
const MAX_PARALLEL_SOURCES: usize = 8;
const ALIAS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);
const ISLAMHOUSE_BASE: &str = "https://api3.islamhouse.com/v3/paV29H2gm56kvLPy/main";

const DEFAULT_ARABIC_SOURCES: &[&str] = &[
    "ia_arabic_books",
    "ia_col_ketabpedia",
    "wikisource_ar",
    "openalex_ar_books",
    "doaj_ar_all",
    "islamhouse_books",
    "zenodo_ar_books",
    "nyu_aco",
];

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ArabicBookSource {
    pub(crate) id: String,
    pub(crate) name_ar: String,
    pub(crate) name_en: String,
    pub(crate) driver: String,
    pub(crate) category: String,
    pub(crate) category_ar: String,
    pub(crate) formats: Vec<String>,
    pub(crate) estimated_items: u64,
    pub(crate) source_url: String,
    #[serde(default)]
    pub(crate) config: Value,
}

pub(crate) fn catalog() -> &'static [ArabicBookSource] {
    static CATALOG: OnceLock<Vec<ArabicBookSource>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!("../../resources/arabic_book_sources.json"))
            .expect("embedded arabic_book_sources.json must be valid JSON")
    })
}

pub(crate) fn list_sources(
    category: Option<&str>,
    driver: Option<&str>,
    format: Option<&str>,
    query: Option<&str>,
    limit: usize,
    offset: usize,
) -> Result<Value, &'static str> {
    if !(1..=100).contains(&limit) {
        return Err("invalid_catalog_query");
    }
    let all = catalog();
    let cat_filter = category.map(|s| s.trim().to_ascii_lowercase());
    let drv_filter = driver.map(|s| s.trim().to_ascii_lowercase());
    let fmt_filter = format.map(|s| s.trim().to_ascii_lowercase());
    let q_norm = query.map(normalize_arabic).filter(|s| !s.is_empty());

    let mut categories: BTreeMap<&str, (&str, usize, u64)> = BTreeMap::new();
    let mut drivers: BTreeMap<&str, usize> = BTreeMap::new();
    for src in all {
        let entry =
            categories
                .entry(src.category.as_str())
                .or_insert((src.category_ar.as_str(), 0, 0));
        entry.1 += 1;
        entry.2 = entry.2.saturating_add(src.estimated_items);
        *drivers.entry(src.driver.as_str()).or_insert(0) += 1;
    }

    let matched: Vec<&ArabicBookSource> = all
        .iter()
        .filter(|src| {
            if let Some(c) = &cat_filter
                && src.category != *c
            {
                return false;
            }
            if let Some(d) = &drv_filter
                && src.driver != *d
            {
                return false;
            }
            if let Some(f) = &fmt_filter
                && !src.formats.iter().any(|item| item.eq_ignore_ascii_case(f))
            {
                return false;
            }
            if let Some(q) = &q_norm {
                let hay = normalize_arabic(&format!(
                    "{} {} {} {} {}",
                    src.id, src.name_ar, src.name_en, src.category, src.category_ar
                ));
                if !hay.contains(q) {
                    return false;
                }
            }
            true
        })
        .collect();

    let page: Vec<Value> = matched
        .iter()
        .skip(offset)
        .take(limit)
        .map(|src| {
            json!({
                "id": src.id,
                "name_ar": src.name_ar,
                "name_en": src.name_en,
                "driver": src.driver,
                "category": src.category,
                "category_ar": src.category_ar,
                "formats": src.formats,
                "estimated_items": src.estimated_items,
                "source_url": src.source_url,
            })
        })
        .collect();

    let category_summary: Vec<Value> = categories
        .into_iter()
        .map(|(slug, (ar, count, items))| {
            json!({
                "category": slug,
                "category_ar": ar,
                "source_count": count,
                "estimated_items": items,
            })
        })
        .collect();

    Ok(json!({
        "state": "completed",
        "total_sources": all.len(),
        "matching_sources": matched.len(),
        "offset": offset,
        "limit": limit,
        "categories": category_summary,
        "drivers": drivers,
        "sources": page,
    }))
}

pub(crate) struct ArabicSearchOptions<'a> {
    pub title_aliases: &'a [String],
    pub author_aliases: &'a [String],
    pub language: Option<&'a str>,
}

pub(crate) async fn search(
    title: &str,
    author: Option<&str>,
    category: Option<&str>,
    requested_sources: &[String],
    options: ArabicSearchOptions<'_>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    validate_query(title, author, limit)?;
    if requested_sources.len() > MAX_PARALLEL_SOURCES {
        return Err("too_many_arabic_sources");
    }

    let titles = super::catalog::variants(Some(title), options.title_aliases)?;
    let authors = super::catalog::variants(author, options.author_aliases)?;
    if let Some(code) = options.language {
        super::catalog::validate_language(code)?;
    }
    let mut selected = select_sources(category, requested_sources)?;
    if requested_sources.is_empty()
        && category.is_none()
        && (options.language.is_some() || !options.title_aliases.is_empty())
        && let Some(identity) = catalog().iter().find(|src| src.id == "open_library_ar")
    {
        selected.push(identity);
    }
    let per_source = limit.clamp(8, 12);
    let local_author = authors
        .iter()
        .find(|word| has_arabic(word))
        .or(authors.first())
        .copied();
    let options = &options;
    let titles = &titles;
    let mut outcomes = Vec::with_capacity(selected.len());
    for batch in selected.chunks(MAX_PARALLEL_SOURCES) {
        let futures = batch.iter().copied().map(|src| async move {
            let mut failures = BTreeMap::new();
            let res = search_one(
                src,
                title,
                author,
                titles,
                local_author,
                per_source,
                options,
                cancel,
                &mut failures,
            )
            .await;
            (src, res, failures)
        });
        outcomes.extend(join_all(futures).await);
    }

    let mut queried_sources = Vec::with_capacity(outcomes.len());
    let mut candidates = Vec::new();

    if cancel.is_cancelled() {
        return Err("cancelled");
    }
    let mut failed_sources = 0;
    let mut partial_sources = 0;
    for (src, outcome, query_failures) in outcomes {
        let mut source = json!({
            "id":src.id, "name_ar":src.name_ar, "driver":src.driver, "category":src.category
        });
        match outcome {
            Ok(items) => {
                source["status"] = json!(if query_failures.is_empty() {
                    "ok"
                } else {
                    partial_sources += 1;
                    "partial"
                });
                source["result_count"] = json!(items.len());
                candidates.extend(items);
            }
            Err(code) => {
                failed_sources += 1;
                source["status"] = json!("error");
                source["error"] = json!(code);
                source["result_count"] = json!(0);
            }
        }
        if !query_failures.is_empty() {
            source["query_failures"] = json!(query_failures);
        }
        queried_sources.push(source);
    }
    let all_failed = failed_sources == queried_sources.len();
    let status = if all_failed {
        "failed"
    } else if failed_sources + partial_sources > 0 {
        "partial"
    } else {
        "complete"
    };

    let (releases, related) =
        rank_candidates(candidates, titles, &authors, options.language, limit);
    let mut result = json!({
        "state": if all_failed { "failed" } else { "completed" },
        "coverage_status": status,
        "source": "arabic",
        "scope": "arabic_book_release",
        "catalog_size": catalog().len(),
        "requested_language": options.language,
        "queried_sources": queried_sources,
        "releases": releases,
        "related": related,
    });
    if all_failed {
        result["error"] = json!({"code":"arabic_catalog_sources_failed"});
    }
    Ok(result)
}

fn select_sources(
    category: Option<&str>,
    requested_sources: &[String],
) -> Result<Vec<&'static ArabicBookSource>, &'static str> {
    let all = catalog();
    if !requested_sources.is_empty() {
        let mut chosen = Vec::with_capacity(requested_sources.len());
        let mut seen = HashSet::new();
        for id in requested_sources {
            let trimmed = id.trim();
            if !seen.insert(trimmed) {
                continue;
            }
            let src = all
                .iter()
                .find(|s| s.id == trimmed)
                .ok_or("unknown_arabic_book_source")?;
            chosen.push(src);
        }
        return Ok(chosen);
    }

    if let Some(cat) = category.map(|c| c.trim().to_ascii_lowercase()) {
        let mut matches: Vec<&ArabicBookSource> =
            all.iter().filter(|s| s.category == cat).collect();
        if matches.is_empty() {
            return Err("unknown_arabic_book_category");
        }
        matches.sort_by(|a, b| b.estimated_items.cmp(&a.estimated_items));
        // Pick up to 6 sources preferring driver diversity first, then highest estimated_items
        let mut chosen = Vec::new();
        let mut used_drivers = HashSet::new();
        for src in &matches {
            if chosen.len() >= 6 {
                break;
            }
            if used_drivers.insert(src.driver.as_str()) {
                chosen.push(*src);
            }
        }
        for src in &matches {
            if chosen.len() >= 6 {
                break;
            }
            if !chosen.iter().any(|c| c.id == src.id) {
                chosen.push(*src);
            }
        }
        return Ok(chosen);
    }

    let chosen: Vec<&ArabicBookSource> = DEFAULT_ARABIC_SOURCES
        .iter()
        .filter_map(|id| all.iter().find(|s| s.id == *id))
        .collect();
    Ok(chosen)
}

async fn search_one(
    src: &ArabicBookSource,
    primary_title: &str,
    primary_author: Option<&str>,
    titles: &[&str],
    author: Option<&str>,
    limit: usize,
    options: &ArabicSearchOptions<'_>,
    cancel: &CancellationToken,
    failures: &mut BTreeMap<usize, &'static str>,
) -> Result<Vec<Value>, &'static str> {
    match src.driver.as_str() {
        "archive_collection" | "archive_query" => {
            search_archive(src, titles, author, limit, cancel).await
        }
        "islamhouse" | "islamhouse_category" => {
            search_islamhouse(src, titles, author, limit, cancel).await
        }
        "wikisource_ar" => {
            search_wikisource(src, titles, options.language.is_some(), limit, cancel).await
        }
        "open_library_ar" => {
            let res = super::catalog::search(
                primary_title,
                primary_author,
                options.title_aliases,
                options.author_aliases,
                options.language.or(Some("ara")),
                limit,
                cancel,
            )
            .await?;
            Ok(res["works"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|w| {
                    json!({
                        "source_id": src.id,
                        "source_name_ar": src.name_ar,
                        "driver": src.driver,
                        "category": src.category,
                        "identifier": w["work_id"],
                        "title": w["title"],
                        "authors": w["authors"],
                        "year": w["first_publish_year"],
                        "source_url": w["source_url"],
                        "matching_editions": w["matching_editions"],
                        "catalog_title_match": true,
                        "catalog_author_match": w["author_match"] == "matched",
                    })
                })
                .collect())
        }
        _ => {
            let mut rows = Vec::new();
            let mut first_error = None;
            let mut succeeded = false;
            let mut seen = HashSet::new();
            for (index, title) in titles.iter().enumerate() {
                if cancel.is_cancelled() {
                    return Err("cancelled");
                }
                if index > 0 && src.driver == "librivox_ar" {
                    tokio::select! {
                        _ = cancel.cancelled() => return Err("cancelled"),
                        _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {}
                    }
                }
                let lookup = search_title(src, title, author, limit, cancel);
                let outcome = if titles.len() == 1 {
                    lookup.await
                } else {
                    tokio::time::timeout(ALIAS_TIMEOUT, lookup)
                        .await
                        .unwrap_or(Err("catalog_alias_timeout"))
                };
                match outcome {
                    Ok(found) => {
                        succeeded = true;
                        rows.extend(found.into_iter().filter(|item| {
                            let key = item["identifier"].as_str().unwrap_or_default();
                            key.is_empty() || seen.insert(key.to_owned())
                        }));
                    }
                    Err(error) => {
                        first_error.get_or_insert(error);
                        failures.insert(index + 1, error);
                    }
                }
            }
            if succeeded {
                Ok(rows)
            } else {
                Err(first_error.unwrap_or("invalid_catalog_query"))
            }
        }
    }
}

async fn search_title(
    src: &ArabicBookSource,
    title: &str,
    author: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<Value>, &'static str> {
    match src.driver.as_str() {
        "openalex_ar" => search_openalex(src, title, author, limit, cancel).await,
        "doaj_ar" => search_doaj(src, title, author, limit, cancel).await,
        "zenodo_ar" => search_zenodo(src, title, author, limit, cancel).await,
        "turath" => search_turath(src, title, limit, cancel).await,
        "nyu_aco" => super::nyu_aco::search(title, limit, cancel).await,
        "gutenberg_ar" => {
            let q = format!("l.ar {}", title.trim());
            let res = super::open_editions::gutenberg(&q, author, limit, cancel).await?;
            Ok(res["releases"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| {
                    let id = r["id"].as_u64().unwrap_or(0);
                    json!({
                        "source_id": src.id,
                        "source_name_ar": src.name_ar,
                        "driver": src.driver,
                        "category": src.category,
                        "identifier": id.to_string(),
                        "title": r["title"],
                        "byline": r["byline"],
                        "source_url": r["source_url"],
                        "languages": ["ara"],
                        "text_reference": r["text_reference"],
                    })
                })
                .collect())
        }
        "librivox_ar" => {
            let res = super::open_editions::librivox(title, author, limit, cancel).await?;
            Ok(res["releases"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|record| language_is(&record["language"], "ara"))
                .map(|r| {
                    json!({
                        "source_id": src.id,
                        "source_name_ar": src.name_ar,
                        "driver": src.driver,
                        "category": src.category,
                        "identifier": r["id"].to_string(),
                        "title": r["title"],
                        "authors": r["authors"],
                        "source_url": r["source_url"],
                        "languages": ["ara"],
                        "download_url": r["audio_zip_url"],
                    })
                })
                .collect())
        }
        _ => Err("unsupported_arabic_driver"),
    }
}

async fn search_archive(
    src: &ArabicBookSource,
    titles: &[&str],
    author: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<Value>, &'static str> {
    let clauses = titles
        .iter()
        .map(|title| sanitize_solr(title))
        .filter(|title| !title.is_empty())
        .map(|title| format!("title:\"{title}\""))
        .collect::<Vec<_>>();
    if clauses.is_empty() {
        return Err("invalid_catalog_query");
    }
    let titles_clause = clauses.join(" OR ");
    let mut terms = titles_clause.clone();
    if let Some(auth) = author.map(sanitize_solr).filter(|s| !s.is_empty()) {
        terms = format!("(({titles_clause}) AND creator:\"{auth}\")^6 OR ({titles_clause})");
    }

    let query = if src.driver == "archive_collection" {
        let col = src.config["collection"]
            .as_str()
            .ok_or("invalid_source_config")?;
        if src.config["enforce_arabic"].as_bool() == Some(true) {
            format!("collection:\"{col}\" AND (language:Arabic OR language:ara) AND ({terms})")
        } else {
            format!("collection:\"{col}\" AND ({terms})")
        }
    } else {
        let filter = src.config["filter"]
            .as_str()
            .ok_or("invalid_source_config")?;
        format!("({filter}) AND ({terms})")
    };

    let mut url = Url::parse("https://archive.org/advancedsearch.php").expect("fixed URL");
    url.query_pairs_mut()
        .append_pair("q", &query)
        .append_pair("fl[]", "identifier")
        .append_pair("fl[]", "title")
        .append_pair("fl[]", "creator")
        .append_pair("fl[]", "date")
        .append_pair("fl[]", "mediatype")
        .append_pair("fl[]", "language")
        .append_pair("fl[]", "downloads")
        .append_pair("rows", &limit.to_string())
        .append_pair("page", "1")
        .append_pair("output", "json");

    let bytes = fetch_bytes(url, MAX_API_BYTES, cancel).await?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")?;
    let docs = body["response"]["docs"]
        .as_array()
        .ok_or("invalid_catalog_response")?;

    let mut out = Vec::with_capacity(docs.len());
    for doc in docs {
        let Some(ident) = label(&doc["identifier"]) else {
            continue;
        };
        let title_str = string_or_first(&doc["title"]).unwrap_or(ident);
        let authors = string_list(&doc["creator"]);
        out.push(json!({
            "source_id": src.id,
            "source_name_ar": src.name_ar,
            "driver": src.driver,
            "category": src.category,
            "identifier": ident,
            "title": title_str,
            "authors": authors,
            "date": string_or_first(&doc["date"]),
            "mediatype": label(&doc["mediatype"]),
            "languages": string_list(&doc["language"]),
            "downloads": doc["downloads"].as_u64(),
            "source_url": format!("https://archive.org/details/{ident}"),
            "download_directory_url": format!("https://archive.org/download/{ident}"),
            "resolve_download": {"action": "resolve_download", "source_id": src.id, "identifier": ident},
        }));
    }
    Ok(out)
}

async fn search_islamhouse(
    src: &ArabicBookSource,
    titles: &[&str],
    author: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<Value>, &'static str> {
    let section = src.config["section"].as_str().unwrap_or("books");
    let url_str = if src.driver == "islamhouse_category" {
        let cat_id = src.config["category_id"]
            .as_str()
            .ok_or("invalid_source_config")?;
        format!("{ISLAMHOUSE_BASE}/get-category-items/{cat_id}/{section}/ar/ar/1/50/json")
    } else {
        format!("{ISLAMHOUSE_BASE}/{section}/ar/ar/1/50/json")
    };
    let url = Url::parse(&url_str).map_err(|_| "invalid_source_config")?;
    let bytes = fetch_bytes(url, MAX_API_BYTES, cancel).await?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")?;
    let rows = body["data"].as_array().ok_or("invalid_catalog_response")?;

    let tokens = titles
        .iter()
        .flat_map(|title| arabic_tokens(title))
        .collect::<Vec<_>>();
    let author_tokens = author.map(arabic_tokens).unwrap_or_default();

    let mut scored: Vec<(usize, Value)> = Vec::new();
    for item in rows {
        let Some(item_title) = label(&item["title"]) else {
            continue;
        };
        let desc = label(&item["description"]).unwrap_or_default();
        let authors: Vec<String> = item["prepared_by"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| label(&p["title"]).map(str::to_owned))
            .collect();
        let hay = normalize_arabic(&format!("{item_title} {desc} {}", authors.join(" ")));
        let title_hits = tokens.iter().filter(|t| hay.contains(t.as_str())).count();
        let auth_hits = author_tokens
            .iter()
            .filter(|t| hay.contains(t.as_str()))
            .count();
        // For category browsing or matching queries, require at least one token hit unless caller passed "*"
        if !titles.contains(&"*") && title_hits == 0 && auth_hits == 0 {
            continue;
        }
        let downloads: Vec<Value> = item["attachments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|att| {
                let u = label(&att["url"])?;
                if !u.starts_with("https://") {
                    return None;
                }
                Some(json!({
                    "format": label(&att["extension_type"]).unwrap_or("file").to_ascii_lowercase(),
                    "size": label(&att["size"]),
                    "url": u,
                }))
            })
            .collect();
        let primary_url = downloads.first().and_then(|d| d["url"].as_str());
        let id = item["id"]
            .as_u64()
            .map(|v| v.to_string())
            .unwrap_or_default();
        scored.push((
            title_hits * 3 + auth_hits,
            json!({
                "source_id": src.id,
                "source_name_ar": src.name_ar,
                "driver": src.driver,
                "category": src.category,
                "identifier": id,
                "title": item_title,
                "authors": authors,
                "source_url": format!("https://islamhouse.com/ar/books/{id}/"),
                "download_url": primary_url,
                "download_urls": downloads,
            }),
        ));
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(scored.into_iter().take(limit).map(|(_, v)| v).collect())
}

async fn search_wikisource(
    src: &ArabicBookSource,
    titles: &[&str],
    require_language: bool,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<Value>, &'static str> {
    let terms = titles
        .iter()
        .map(|title| sanitize_solr(title))
        .filter(|term| !term.is_empty())
        .collect::<Vec<_>>();
    let mut query = match terms.as_slice() {
        [] => return Err("invalid_catalog_query"),
        [term] => term.to_owned(),
        _ => {
            let phrases = terms
                .iter()
                .map(|term| format!("\"{term}\""))
                .collect::<Vec<_>>();
            format!("({})", phrases.join(" OR "))
        }
    };
    if let Some(category) = src.config["category"].as_str() {
        query.push_str(&format!(" incategory:\"{}\"", category.replace('"', "")));
    }
    let hits = wikisource_query(&query, limit, cancel).await?;
    let editions = if require_language && !hits.is_empty() {
        super::wiki_editions::lookup(&hits, cancel).await?
    } else {
        BTreeMap::new()
    };

    let mut out = Vec::with_capacity(hits.len());
    for hit in hits {
        let Some(page_title) = label(&hit["title"]) else {
            continue;
        };
        let epub_url = wikisource_export_url(page_title, "epub");
        let pdf_url = wikisource_export_url(page_title, "pdf");
        let mut page_url = Url::parse("https://ar.wikisource.org/wiki/").expect("fixed URL");
        page_url
            .path_segments_mut()
            .expect("mutable path")
            .pop_if_empty()
            .push(&page_title.replace(' ', "_"));
        let mut row = json!({
            "source_id": src.id,
            "source_name_ar": src.name_ar,
            "driver": src.driver,
            "category": src.category,
            "identifier": page_title,
            "title": page_title,
            "source_url": page_url.as_str(),
            "download_url": epub_url,
            "download_urls": [
                {"format": "epub", "url": epub_url},
                {"format": "pdf", "url": pdf_url},
            ],
        });
        let edition_title = page_title.split('/').next().unwrap_or(page_title);
        if let Some((entity, codes)) = editions.get(edition_title) {
            row["languages"] = json!(codes);
            row["edition_language_source"] =
                json!(format!("https://www.wikidata.org/wiki/{entity}#P407"));
        }
        out.push(row);
    }
    Ok(out)
}

async fn wikisource_query(
    srsearch: &str,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<Value>, &'static str> {
    let mut url = Url::parse("https://ar.wikisource.org/w/api.php").expect("fixed URL");
    url.query_pairs_mut()
        .append_pair("action", "query")
        .append_pair("list", "search")
        .append_pair("srsearch", srsearch)
        .append_pair("srnamespace", "0")
        .append_pair("format", "json")
        .append_pair("srlimit", &limit.to_string());

    let bytes = fetch_bytes(url, MAX_API_BYTES, cancel).await?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")?;
    Ok(body["query"]["search"]
        .as_array()
        .ok_or("invalid_catalog_response")?
        .clone())
}

async fn search_openalex(
    src: &ArabicBookSource,
    title: &str,
    author: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<Value>, &'static str> {
    let mut filter = "language:ar,type:book,open_access.is_oa:true".to_owned();
    if let Some(fid) = src.config["field_id"].as_str() {
        filter.push_str(&format!(",primary_topic.field.id:{fid}"));
    } else if let Some(sfid) = src.config["subfield_id"].as_str() {
        filter.push_str(&format!(",primary_topic.subfield.id:{sfid}"));
    }
    let search_q = [Some(title.trim()), author.map(str::trim)]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");

    let mut url = Url::parse("https://api.openalex.org/works").expect("fixed URL");
    url.query_pairs_mut()
        .append_pair("filter", &filter)
        .append_pair("search", &search_q)
        .append_pair("per-page", &limit.to_string());

    let bytes = fetch_bytes(url, MAX_API_BYTES, cancel).await?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")?;
    let results = body["results"]
        .as_array()
        .ok_or("invalid_catalog_response")?;

    let mut out = Vec::with_capacity(results.len());
    for work in results {
        let Some(work_title) = label(&work["title"]) else {
            continue;
        };
        let authors: Vec<String> = work["authorships"]
            .as_array()
            .into_iter()
            .flatten()
            .take(12)
            .filter_map(|a| label(&a["author"]["display_name"]).map(str::to_owned))
            .collect();
        let direct_pdf = label(&work["best_oa_location"]["pdf_url"])
            .filter(|u| u.starts_with("https://") || u.starts_with("http://"));
        let oa_landing = label(&work["open_access"]["oa_url"])
            .filter(|u| u.starts_with("https://") || u.starts_with("http://"));
        let landing = label(&work["best_oa_location"]["landing_page_url"])
            .or(oa_landing)
            .or_else(|| label(&work["id"]))
            .unwrap_or("https://openalex.org/");
        let mut download_urls = Vec::new();
        if let Some(u) = direct_pdf {
            download_urls.push(json!({"format": "pdf", "url": u}));
        } else if let Some(u) = oa_landing.filter(|u| u.to_ascii_lowercase().ends_with(".pdf")) {
            download_urls.push(json!({"format": "pdf", "url": u}));
        }
        let primary_dl = download_urls.first().and_then(|d| d["url"].as_str());
        out.push(json!({
            "source_id": src.id,
            "source_name_ar": src.name_ar,
            "driver": src.driver,
            "category": src.category,
            "identifier": label(&work["id"]).unwrap_or_default(),
            "title": work_title,
            "authors": authors,
            "year": work["publication_year"].as_u64(),
            "languages": string_list(&work["language"]),
            "source_url": landing,
            "download_url": primary_dl,
            "download_urls": download_urls,
        }));
    }
    Ok(out)
}

async fn search_doaj(
    src: &ArabicBookSource,
    title: &str,
    author: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<Value>, &'static str> {
    let clean_title = sanitize_solr(title);
    let mut clauses = vec!["bibjson.journal.language:AR".to_owned()];
    if let Some(issn) = src.config["issn"].as_str() {
        clauses.push(format!("bibjson.journal.issns:\"{issn}\""));
    }
    if !clean_title.is_empty() {
        clauses.push(format!("({clean_title})"));
    }
    if let Some(auth) = author.map(sanitize_solr).filter(|s| !s.is_empty()) {
        clauses.push(format!("({auth})"));
    }
    let query_str = clauses.join(" AND ");
    let mut url = Url::parse("https://doaj.org/api/search/articles/").expect("fixed URL");
    url.path_segments_mut()
        .expect("mutable path")
        .pop_if_empty()
        .push(&query_str);
    url.query_pairs_mut()
        .append_pair("pageSize", &limit.to_string());

    let bytes = fetch_bytes(url, MAX_API_BYTES, cancel).await?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")?;
    let results = body["results"]
        .as_array()
        .ok_or("invalid_catalog_response")?;

    let mut out = Vec::with_capacity(results.len());
    for row in results {
        let bj = &row["bibjson"];
        let Some(work_title) = label(&bj["title"]) else {
            continue;
        };
        let authors: Vec<String> = bj["author"]
            .as_array()
            .into_iter()
            .flatten()
            .take(12)
            .filter_map(|a| label(&a["name"]).map(str::to_owned))
            .collect();
        let downloads: Vec<Value> = bj["link"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|link| {
                if link["type"].as_str() != Some("fulltext") {
                    return None;
                }
                let u = label(&link["url"])?;
                if !u.starts_with("https://") && !u.starts_with("http://") {
                    return None;
                }
                let fmt = match label(&link["content_type"]).map(|s| s.to_ascii_lowercase()) {
                    Some(ct) if ct.contains("pdf") => "pdf".to_owned(),
                    Some(ct) if ct.contains("html") => "html".to_owned(),
                    Some(ct) if ct.contains("epub") => "epub".to_owned(),
                    _ if u.to_ascii_lowercase().ends_with(".pdf") => "pdf".to_owned(),
                    _ => "html".to_owned(),
                };
                Some(json!({"format": fmt, "url": u}))
            })
            .collect();
        let primary = downloads
            .iter()
            .find(|d| d["format"] == "pdf")
            .or_else(|| downloads.first())
            .and_then(|d| d["url"].as_str());
        let id = label(&row["id"]).unwrap_or_default();
        out.push(json!({
            "source_id": src.id,
            "source_name_ar": src.name_ar,
            "driver": src.driver,
            "category": src.category,
            "identifier": id,
            "title": work_title,
            "authors": authors,
            "year": label(&bj["year"]),
            "source_url": primary.unwrap_or(&src.source_url),
            "download_url": primary,
            "download_urls": downloads,
        }));
    }
    Ok(out)
}

async fn search_zenodo(
    src: &ArabicBookSource,
    title: &str,
    author: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<Value>, &'static str> {
    let q = [Some(title.trim()), author.map(str::trim)]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut url = Url::parse("https://zenodo.org/api/records").expect("fixed URL");
    url.query_pairs_mut()
        .append_pair("q", &q)
        .append_pair("type", "publication")
        .append_pair("size", &limit.to_string());

    let bytes = fetch_bytes(url, MAX_API_BYTES, cancel).await?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")?;
    let hits = body["hits"]["hits"]
        .as_array()
        .ok_or("invalid_catalog_response")?;

    let mut out = Vec::with_capacity(hits.len());
    for hit in hits {
        let Some(rec_title) = label(&hit["metadata"]["title"]) else {
            continue;
        };
        let authors: Vec<String> = hit["metadata"]["creators"]
            .as_array()
            .into_iter()
            .flatten()
            .take(12)
            .filter_map(|c| label(&c["name"]).map(str::to_owned))
            .collect();
        let files: Vec<Value> = hit["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| {
                let u = label(&f["links"]["self"])?;
                let key = label(&f["key"]).unwrap_or("file");
                let ext = key
                    .rsplit_once('.')
                    .map(|(_, e)| e.to_ascii_lowercase())
                    .unwrap_or_else(|| "bin".to_owned());
                Some(json!({
                    "filename": key,
                    "format": ext,
                    "size_bytes": f["size"].as_u64(),
                    "url": u,
                }))
            })
            .collect();
        let primary = files.first().and_then(|f| f["url"].as_str());
        let id = hit["id"]
            .as_u64()
            .map(|v| v.to_string())
            .unwrap_or_default();
        out.push(json!({
            "source_id": src.id,
            "source_name_ar": src.name_ar,
            "driver": src.driver,
            "category": src.category,
            "identifier": id,
            "title": rec_title,
            "authors": authors,
            "date": label(&hit["metadata"]["publication_date"]),
            "publication_type": label(&hit["metadata"]["resource_type"]["type"]),
            "languages": hit["metadata"]["languages"].as_array().into_iter().flatten()
                .filter_map(|language| label(&language["id"])).collect::<Vec<_>>(),
            "source_url": label(&hit["links"]["self_html"]).unwrap_or("https://zenodo.org/"),
            "download_url": primary,
            "download_urls": files,
        }));
    }
    Ok(out)
}

async fn search_turath(
    src: &ArabicBookSource,
    title: &str,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<Value>, &'static str> {
    let mut url = Url::parse("https://api.turath.io/search").expect("fixed URL");
    url.query_pairs_mut()
        .append_pair("q", title.trim())
        .append_pair("ver", "3");
    let bytes = fetch_bytes(url, MAX_API_BYTES, cancel).await?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")?;
    let rows = body["data"].as_array().ok_or("invalid_catalog_response")?;
    let mut seen = HashSet::new();
    let mut picked: Vec<(u64, String)> = Vec::new();
    for row in rows {
        let Some(book_id) = row["book_id"].as_u64() else {
            continue;
        };
        if !seen.insert(book_id) {
            continue;
        }
        let snippet = label(&row["text"])
            .unwrap_or_default()
            .chars()
            .take(180)
            .collect::<String>();
        picked.push((book_id, snippet));
        if picked.len() >= limit.min(6) {
            break;
        }
    }

    // Resolve real book titles & metadata concurrently from Turath /book endpoint
    let meta_futs = picked.iter().map(|(book_id, _)| async move {
        let meta_url = Url::parse(&format!("https://api.turath.io/book?id={book_id}&ver=3"))
            .expect("fixed numeric URL");
        let bytes = fetch_bytes(meta_url, MAX_API_BYTES, cancel).await.ok()?;
        let val: Value = serde_json::from_slice(&bytes).ok()?;
        let meta = if val["meta"].is_object() {
            &val["meta"]
        } else {
            &val
        };
        let name = label(&meta["name"]).map(str::to_owned)?;
        let info = label(&meta["info"]).map(|s| s.chars().take(240).collect::<String>());
        Some((name, info))
    });
    let metas = join_all(meta_futs).await;

    let mut out = Vec::with_capacity(picked.len());
    for ((book_id, snippet), meta) in picked.into_iter().zip(metas) {
        let (book_title, info) = meta.unwrap_or_else(|| (format!("كتاب تراث رقم {book_id}"), None));
        out.push(json!({
            "source_id": src.id,
            "source_name_ar": src.name_ar,
            "driver": src.driver,
            "category": src.category,
            "identifier": book_id.to_string(),
            "title": book_title,
            "info": info,
            "snippet": snippet,
            "source_url": format!("https://app.turath.io/book/{book_id}"),
        }));
    }
    Ok(out)
}

pub(crate) async fn resolve_download(
    source_id: &str,
    identifier: &str,
    format: Option<&str>,
    file_name: Option<&str>,
    offset: usize,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    let ident = identifier.trim();
    if ident.is_empty() || ident.len() > 240 || ident.chars().any(char::is_control) {
        return Err("invalid_catalog_query");
    }
    let src = catalog()
        .iter()
        .find(|s| s.id == source_id.trim())
        .ok_or("unknown_arabic_book_source")?;

    let report = match src.driver.as_str() {
        "archive_collection" | "archive_query" => {
            if matches!(ident, "." | "..")
                || !ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err("invalid_catalog_query");
            }
            let url = Url::parse(&format!("https://archive.org/metadata/{ident}/files"))
                .map_err(|_| "invalid_catalog_query")?;
            let (status, bytes) = fetch_payload(url, MAX_API_BYTES, cancel).await?;
            if status == reqwest::StatusCode::NOT_FOUND {
                return Err("book_not_found");
            }
            let body: Value =
                serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")?;
            let files = body["result"]
                .as_array()
                .ok_or("invalid_catalog_response")?;
            let mut downloads = Vec::new();
            for file in files {
                if file["private"] == true || file["private"] == "true" {
                    continue;
                }
                let Some(name) =
                    label(&file["name"]).filter(|name| crate::torrent::safe_components(name))
                else {
                    continue;
                };
                let Some((_, ext)) = name.rsplit_once('.') else {
                    continue;
                };
                let ext_lower = ext.to_ascii_lowercase();
                if !matches!(
                    ext_lower.as_str(),
                    "pdf"
                        | "epub"
                        | "mobi"
                        | "azw3"
                        | "kfx"
                        | "djvu"
                        | "docx"
                        | "doc"
                        | "rtf"
                        | "txt"
                        | "mp3"
                        | "ogg"
                        | "m4b"
                        | "m4a"
                        | "flac"
                        | "opus"
                        | "wav"
                        | "zip"
                        | "rar"
                        | "7z"
                        | "cbz"
                        | "cbr"
                ) {
                    continue;
                }
                let mut dl_url = Url::parse(&format!("https://archive.org/download/{ident}/"))
                    .expect("fixed URL");
                if let Ok(mut segs) = dl_url.path_segments_mut() {
                    segs.pop_if_empty();
                    for seg in name.split('/') {
                        if !seg.is_empty() {
                            segs.push(seg);
                        }
                    }
                }
                let size_bytes = file["size"]
                    .as_u64()
                    .or_else(|| file["size"].as_str().and_then(|s| s.parse().ok()));
                downloads.push(json!({
                    "filename": name,
                    "format": ext_lower,
                    "size_bytes": size_bytes,
                    "url": dl_url.as_str(),
                }));
            }
            // Prefer PDF/EPUB/MP3 first
            downloads.sort_by_key(|d| match d["format"].as_str().unwrap_or("") {
                "epub" => 0,
                "pdf" => 1,
                "mp3" | "m4b" | "ogg" => 2,
                "zip" => 3,
                _ => 4,
            });
            Ok(json!({
                "state": "completed",
                "source_id": src.id,
                "driver": src.driver,
                "identifier": ident,
                "source_url": format!("https://archive.org/details/{ident}"),
                "files": downloads,
            }))
        }
        "wikisource_ar" => {
            let mut query = Url::parse("https://ar.wikisource.org/w/api.php").expect("fixed URL");
            query
                .query_pairs_mut()
                .append_pair("action", "query")
                .append_pair("titles", ident)
                .append_pair("redirects", "1")
                .append_pair("format", "json")
                .append_pair("formatversion", "2");
            let bytes = fetch_bytes(query, MAX_API_BYTES, cancel).await?;
            let body: Value =
                serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")?;
            let page = body["query"]["pages"]
                .as_array()
                .and_then(|pages| pages.first())
                .ok_or("invalid_catalog_response")?;
            if page["missing"] == true || page["invalid"] == true || page["ns"] != 0 {
                return Err("book_not_found");
            }
            let title = label(&page["title"]).ok_or("invalid_catalog_response")?;
            Ok(json!({
                "state": "completed", "source_id": src.id, "driver": src.driver, "identifier": title,
                "files": [
                    {"filename": format!("{title}.epub"), "format":"epub", "url":wikisource_export_url(title, "epub")},
                    {"filename": format!("{title}.pdf"), "format":"pdf", "url":wikisource_export_url(title, "pdf")},
                ]
            }))
        }
        "nyu_aco" => super::nyu_aco::resolve(ident, cancel).await,
        "gutenberg_ar" => {
            let id = ident
                .parse::<u32>()
                .ok()
                .filter(|value| *value > 0)
                .ok_or("invalid_catalog_query")?;
            let url = super::open_editions::gutenberg_epub(id, cancel).await?;
            Ok(json!({
                "state": "completed", "source_id": src.id, "driver": src.driver, "identifier": ident,
                "files":[{"filename":format!("{id}.epub"),"format":"epub","url":url.as_str()}]
            }))
        }
        "librivox_ar" => {
            let id = ident
                .parse::<u64>()
                .ok()
                .filter(|value| *value > 0)
                .ok_or("invalid_catalog_query")?;
            let mut api =
                Url::parse("https://librivox.org/api/feed/audiobooks/").expect("fixed URL");
            api.query_pairs_mut()
                .append_pair("id", &id.to_string())
                .append_pair("format", "json");
            let bytes = fetch_bytes(api, MAX_API_BYTES, cancel).await?;
            let body: Value =
                serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")?;
            let record = body["books"]
                .as_array()
                .and_then(|books| books.first())
                .ok_or("book_not_found")?;
            if !language_is(&record["language"], "ara") {
                return Err("recording_language_mismatch");
            }
            let url = label(&record["url_zip_file"]).ok_or("book_download_unavailable")?;
            Ok(json!({
                "state":"completed","source_id":src.id,"driver":src.driver,"identifier":ident,
                "files":[{"filename":format!("{id}.zip"),"format":"zip","url":url}]
            }))
        }
        "zenodo_ar" => {
            if !ident.bytes().all(|b| b.is_ascii_digit()) {
                return Err("invalid_catalog_query");
            }
            let url = Url::parse(&format!("https://zenodo.org/api/records/{ident}"))
                .map_err(|_| "invalid_catalog_query")?;
            let bytes = fetch_bytes(url, MAX_API_BYTES, cancel).await?;
            let body: Value =
                serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")?;
            let files: Vec<Value> = body["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|f| {
                    let u = label(&f["links"]["self"])?;
                    let key = label(&f["key"]).unwrap_or("file");
                    let ext = key
                        .rsplit_once('.')
                        .map(|(_, e)| e.to_ascii_lowercase())
                        .unwrap_or_else(|| "bin".to_owned());
                    Some(json!({
                        "filename": key,
                        "format": ext,
                        "size_bytes": f["size"].as_u64(),
                        "url": u,
                    }))
                })
                .collect();
            Ok(json!({
                "state": "completed",
                "source_id": src.id,
                "driver": src.driver,
                "identifier": ident,
                "files": files,
            }))
        }
        "islamhouse" | "islamhouse_category" => {
            if !ident.bytes().all(|b| b.is_ascii_digit()) {
                return Err("invalid_catalog_query");
            }
            let url = Url::parse(&format!("{ISLAMHOUSE_BASE}/get-item/{ident}/ar/json"))
                .map_err(|_| "invalid_catalog_query")?;
            let bytes = fetch_bytes(url, MAX_API_BYTES, cancel).await?;
            let body: Value =
                serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")?;
            let files: Vec<Value> = body["attachments"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|att| {
                    let u = label(&att["url"])?;
                    if !u.starts_with("https://") {
                        return None;
                    }
                    Some(json!({
                        "format": label(&att["extension_type"]).unwrap_or("file").to_ascii_lowercase(),
                        "size": label(&att["size"]),
                        "url": u,
                    }))
                })
                .collect();
            Ok(json!({
                "state": "completed",
                "source_id": src.id,
                "driver": src.driver,
                "identifier": ident,
                "files": files,
            }))
        }
        _ => Err("resolve_download_not_supported_for_driver"),
    }?;
    super::download_probe::verify(report, format, file_name, offset, cancel).await
}

fn has_arabic(title: &str) -> bool {
    title
        .chars()
        .any(|ch| ('\u{0621}'..='\u{064a}').contains(&ch))
}

fn language_is(value: &Value, code: &str) -> bool {
    let Some(value) = value.as_str() else {
        return false;
    };
    let actual = value.trim().to_ascii_lowercase();
    actual == code
        || matches!(
            (code, actual.as_str()),
            ("ara", "ar" | "arabic" | "العربية")
                | ("eng", "en" | "english")
                | ("fre" | "fra", "fr" | "fre" | "fra" | "french")
        )
}

fn contains_phrase(haystack: &str, phrase: &str) -> bool {
    !phrase.is_empty()
        && haystack.match_indices(phrase).any(|(at, _)| {
            let end = at + phrase.len();
            (at == 0 || haystack.as_bytes()[at - 1] == b' ')
                && (end == haystack.len() || haystack.as_bytes()[end] == b' ')
        })
}

fn rank_candidates(
    rows: Vec<Value>,
    titles: &[&str],
    authors: &[&str],
    language: Option<&str>,
    limit: usize,
) -> (Vec<Value>, Vec<Value>) {
    let titles = titles
        .iter()
        .map(|title| normalize_arabic(title))
        .collect::<Vec<_>>();
    let authors = authors
        .iter()
        .map(|author| normalize_arabic(author))
        .collect::<Vec<_>>();
    let mut ranked = rows
        .into_iter()
        .filter_map(|mut item| {
            let raw_title = item["title"].as_str()?;
            let title = normalize_arabic(raw_title);
            let kind = result_kind(&item, raw_title, &title);
            let exact = titles.contains(&title);
            let phrase = titles.iter().any(|name| contains_phrase(&title, name));
            let primary_title = &titles[0];
            let primary_match = contains_phrase(&title, primary_title)
                || item["matching_editions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|edition| edition["title"].as_str())
                    .any(|edition| contains_phrase(&normalize_arabic(edition), primary_title));
            let catalog = item["catalog_title_match"] == true;
            if !exact && !phrase && !catalog {
                return None;
            }
            if let Some(code) = language {
                let editions = item["matching_editions"]
                    .as_array()
                    .is_some_and(|editions| !editions.is_empty());
                let recorded = item["languages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|actual| language_is(actual, code));
                if !editions && !recorded {
                    return None;
                }
            }
            let byline = string_list(&item["authors"]);
            let author_match = item["catalog_author_match"] == true
                || byline.iter().any(|name| {
                    let normalized = normalize_arabic(name);
                    authors
                        .iter()
                        .any(|author| contains_phrase(&normalized, author))
                });
            let title_author = authors.iter().any(|author| contains_phrase(&title, author));
            let byline_conflict = !authors.is_empty() && !byline.is_empty() && !author_match;
            if kind == "book"
                && !authors.is_empty()
                && !author_match
                && !title_author
                && !exact
                && !catalog
            {
                return None;
            }
            let partial = [
                "الجزء",
                "الكتاب الاول",
                "الكتاب الثاني",
                "المجلد",
                "part",
                "volume",
            ]
            .iter()
            .any(|part| contains_phrase(&title, part));
            item["result_kind"] = json!(kind);
            item["title_match"] = json!(if exact {
                "exact"
            } else if phrase {
                "phrase"
            } else {
                "catalog"
            });
            item["author_match"] = json!(if authors.is_empty() {
                "not_requested"
            } else if author_match {
                "matched"
            } else if byline_conflict {
                "unverified_byline"
            } else if title_author {
                "title_claim"
            } else {
                "unverified"
            });
            item["coverage"] = json!(if partial || kind == "chapter" {
                "part_claim"
            } else {
                "unknown"
            });
            if language.is_some() {
                item["language_evidence"] = json!(if !item["matching_editions"].is_null() {
                    "catalog_edition"
                } else if !item["edition_language_source"].is_null() {
                    "wikidata_edition"
                } else {
                    "catalog_item"
                });
            }
            if let Some(map) = item.as_object_mut() {
                map.remove("catalog_title_match");
                map.remove("catalog_author_match");
            }
            Some((
                (
                    author_match,
                    !partial,
                    exact,
                    !byline_conflict,
                    title_author,
                    primary_match,
                    catalog,
                ),
                item,
            ))
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|a, b| b.0.cmp(&a.0));
    let mut seen = HashSet::new();
    let mut releases = Vec::new();
    let mut related = Vec::new();
    for (_, mut item) in ranked {
        let url = item["source_url"].as_str().unwrap_or_default();
        if !url.is_empty() && !seen.insert(url.to_owned()) {
            continue;
        }
        let bucket = if matches!(item["result_kind"].as_str(), Some("book" | "audiobook")) {
            &mut releases
        } else {
            &mut related
        };
        if bucket.len() < limit {
            mark_link_candidates(&mut item);
            bucket.push(item);
        }
    }
    (releases, related)
}

fn result_kind(item: &Value, raw_title: &str, title: &str) -> &'static str {
    if item["driver"] == "doaj_ar"
        || item["publication_type"] == "publication-article"
        || (item["driver"] == "wikisource_ar"
            && (raw_title.starts_with("مجلة ") || raw_title.starts_with("جريدة ")))
    {
        return "article";
    }
    let study_terms = [
        "دراسه حول",
        "دراسه في",
        "بحث في",
        "نقد كتاب",
        "عرض كتاب",
        "مراجعه كتاب",
        "في كتاب",
        "في كتابه",
        "في كتابها",
        "انموذجا",
        "book review",
    ];
    if study_terms.iter().any(|term| contains_phrase(title, term)) {
        return "study";
    }
    if (item["driver"] == "wikisource_ar" && raw_title.contains('/'))
        || ["الفصل الاول", "الفصل الثاني", "chapter"]
            .iter()
            .any(|term| contains_phrase(title, term))
    {
        return "chapter";
    }
    if item["mediatype"] == "audio"
        || item["category"] == "audiobooks"
        || item["driver"] == "librivox_ar"
    {
        return "audiobook";
    }
    "book"
}

fn mark_link_candidates(item: &mut Value) {
    let Some(map) = item.as_object_mut() else {
        return;
    };
    let primary = map.remove("download_url");
    let mut files = map
        .remove("download_urls")
        .and_then(|mut rows| rows.as_array_mut().map(std::mem::take))
        .unwrap_or_default();
    if files.is_empty()
        && let Some(url) = primary.filter(Value::is_string)
    {
        files.push(json!({"url":url}));
    }
    let driver = map
        .get("driver")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let resolver = matches!(
        driver,
        "archive_collection"
            | "archive_query"
            | "wikisource_ar"
            | "zenodo_ar"
            | "islamhouse"
            | "islamhouse_category"
            | "gutenberg_ar"
            | "librivox_ar"
            | "nyu_aco"
    );
    if resolver
        && let (Some(source), Some(identifier)) = (map.get("source_id"), map.get("identifier"))
    {
        map.insert(
            "resolve_download".to_owned(),
            json!({"action":"resolve_download","source_id":source,"identifier":identifier}),
        );
    }
    files.retain(|entry| {
        entry["url"]
            .as_str()
            .is_some_and(|url| url.starts_with("https://"))
            && entry["format"] != "html"
    });
    if !files.is_empty() {
        map.insert("download_candidates".to_owned(), Value::Array(files));
    }
}

fn wikisource_export_url(page_title: &str, format: &str) -> String {
    let mut url = Url::parse("https://ws-export.wmcloud.org/").expect("fixed URL");
    url.query_pairs_mut()
        .append_pair("lang", "ar")
        .append_pair("format", format)
        .append_pair("page", page_title);
    url.into()
}

fn sanitize_solr(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|ch| {
            !matches!(
                ch,
                '"' | '\\' | '(' | ')' | '[' | ']' | '{' | '}' | ':' | '^' | '~' | '*' | '?' | '!'
            )
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_arabic(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.nfd().filter(|ch| !is_combining_mark(*ch)) {
        let mapped = match ch {
            // Strip Arabic diacritics (tashkeel) and tatweel
            '\u{064B}'..='\u{065F}' | '\u{0670}' | '\u{0640}' => continue,
            'أ' | 'إ' | 'آ' | 'ٱ' => 'ا',
            'ى' => 'ي',
            'ة' => 'ه',
            c if c.is_alphanumeric() => c.to_lowercase().next().unwrap_or(c),
            _ => ' ',
        };
        out.push(mapped);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn arabic_tokens(input: &str) -> Vec<String> {
    normalize_arabic(input)
        .split_whitespace()
        .filter(|w| w.chars().count() >= 2)
        .map(str::to_owned)
        .collect()
}

fn string_or_first(value: &Value) -> Option<&str> {
    label(value).or_else(|| value.as_array()?.first().and_then(label))
}

fn string_list(value: &Value) -> Vec<&str> {
    if let Some(single) = label(value) {
        return vec![single];
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(label)
        .take(12)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_catalog_has_over_500_verified_arabic_sources_across_all_genres() {
        let all = catalog();
        assert!(
            all.len() >= 500,
            "expected at least 500 Arabic sources, found {}",
            all.len()
        );
        let mut ids = HashSet::new();
        let mut categories = HashSet::new();
        let mut drivers = HashSet::new();
        for src in all {
            assert!(
                ids.insert(src.id.as_str()),
                "duplicate source id {}",
                src.id
            );
            assert!(!src.name_ar.trim().is_empty());
            assert!(!src.formats.is_empty());
            assert!(
                src.estimated_items > 0,
                "zero estimated_items for {}",
                src.id
            );
            assert!(
                src.source_url.starts_with("https://"),
                "non-https url for {}",
                src.id
            );
            assert!(
                !src.name_ar.contains("بدون نص") && !src.name_ar.contains("غير مكتملة"),
                "maintenance category leaked: {}",
                src.id
            );
            assert!(
                !src.id.contains("no_preview") && !src.id.contains("phonesoftware"),
                "non-book collection leaked: {}",
                src.id
            );
            categories.insert(src.category.as_str());
            drivers.insert(src.driver.as_str());
        }
        assert!(
            categories.len() >= 25,
            "expected broad genre coverage, found {} categories",
            categories.len()
        );
        for required in [
            "novels",
            "literature",
            "poetry",
            "history",
            "philosophy",
            "science",
            "medicine",
            "engineering_tech",
            "computer_science",
            "economics_business",
            "politics_law",
            "quran_tafsir",
            "hadith",
            "fiqh",
            "children_ya",
            "audiobooks",
        ] {
            assert!(
                categories.contains(required),
                "missing required category {required}"
            );
        }
        assert!(drivers.contains("archive_collection"));
        assert!(drivers.contains("archive_query"));
        assert!(drivers.contains("islamhouse"));
        assert!(drivers.contains("wikisource_ar"));
        assert!(drivers.contains("openalex_ar"));
        assert!(drivers.contains("doaj_ar"));
    }

    #[test]
    fn list_sources_filters_by_category_driver_format_and_arabic_query() {
        let res = list_sources(Some("medicine"), None, Some("pdf"), None, 20, 0).unwrap();
        assert!(res["matching_sources"].as_u64().unwrap() >= 5);
        assert!(res["total_sources"].as_u64().unwrap() >= 500);

        let q_res = list_sources(None, None, None, Some("القرآن"), 10, 0).unwrap();
        assert!(q_res["matching_sources"].as_u64().unwrap() >= 1);
    }

    #[test]
    fn ranks_book_identity_and_language_from_metadata() {
        let rows = vec![
            json!({"title":"الأيام النضرة","authors":["اسم مختلف"],"languages":["ara"]}),
            json!({"title":"الأيام الكتاب الأول طه حسين","languages":["Arabic"]}),
            json!({"title":"الأيام","authors":["Ṭāhā Ḥusayn"],"languages":["ar"]}),
            json!({"title":"الأيام","authors":["طه حسين"],"languages":["en"]}),
            json!({"title":"الأيام","authors":["طه حسين"]}),
        ];
        let (result, _) = rank_candidates(
            rows,
            &["الأيام"],
            &["طه حسين", "Taha Husayn"],
            Some("ara"),
            10,
        );
        assert_eq!(result.len(), 2);
        assert_eq!(result[0]["author_match"], "matched");
        assert_eq!(result[0]["title_match"], "exact");
        assert_eq!(result[1]["coverage"], "part_claim");
    }

    #[test]
    fn separates_related_works_without_hiding_the_matching_book() {
        let candidates = vec![
            json!({"title":"البخلاء","authors":["الجاحظ"],"languages":["ara"],"driver":"nyu_aco"}),
            json!({"title":"القيمة الاجتماعية والتاريخية في كتاب البخلاء للجاحظ",
                   "authors":["مؤلف آخر"],"driver":"open_library_ar","languages":["ara"]}),
            json!({"title":"الجاحظ وفن القصص في كتابه البخلاء","authors":["مؤلف آخر"],
                   "driver":"nyu_aco","languages":["ara"]}),
            json!({"title":"البخلاء/الفصل الأول","driver":"wikisource_ar","languages":["ara"]}),
            json!({"title":"البخلاء","driver":"doaj_ar","languages":["ara"]}),
        ];
        let (books, related) =
            rank_candidates(candidates, &["البخلاء"], &["الجاحظ"], Some("ara"), 8);
        assert_eq!(books.len(), 1);
        assert_eq!(books[0]["driver"], "nyu_aco");
        assert_eq!(
            related
                .iter()
                .filter(|item| item["result_kind"] == "study")
                .count(),
            2
        );
        let kinds = related
            .iter()
            .filter_map(|row| row["result_kind"].as_str())
            .collect::<HashSet<_>>();
        assert_eq!(kinds, HashSet::from(["study", "chapter", "article"]));
    }

    #[test]
    fn distinguishes_catalog_link_candidates_from_verified_downloads() {
        let mut row = json!({"driver":"wikisource_ar","source_id":"wikisource_ar","identifier":"كتاب",
                             "download_url":"https://ws-export.wmcloud.org/somebook"});
        mark_link_candidates(&mut row);
        assert_eq!(row["download_candidates"].as_array().unwrap().len(), 1);
        assert!(row.get("download_url").is_none());
        assert_eq!(row["resolve_download"]["identifier"], "كتاب");
    }

    #[test]
    fn normalizes_arabic_diacritics_and_hamza_variants() {
        assert_eq!(normalize_arabic("الأَيَّامُ"), "الايام");
        assert_eq!(normalize_arabic("مكتبةٌ إسلاميّة"), "مكتبه اسلاميه");
    }

    #[test]
    fn selects_default_and_category_sources_cleanly() {
        let defaults = select_sources(None, &[]).unwrap();
        assert_eq!(defaults.len(), DEFAULT_ARABIC_SOURCES.len());

        let hist = select_sources(Some("history"), &[]).unwrap();
        assert!(!hist.is_empty());
        assert!(hist.iter().all(|s| s.category == "history"));

        assert_eq!(
            select_sources(None, &["nonexistent_source_xyz".to_owned()]).unwrap_err(),
            "unknown_arabic_book_source"
        );
    }
}
