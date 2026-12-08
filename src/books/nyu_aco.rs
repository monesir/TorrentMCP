use super::catalog::{fetch_bytes, label};
use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;

const BASE: &str = "https://sites.dlib.nyu.edu/viewer/api";
const FEED_LIMIT: usize = 1024 * 1024;
const MANIFEST_LIMIT: usize = 8 * 1024 * 1024;

fn valid_id(id: &str) -> bool {
    let Some((partner, item)) = id.split_once("_aco") else {
        return false;
    };
    !partner.is_empty()
        && partner.len() <= 32
        && partner.bytes().all(|ch| ch.is_ascii_lowercase())
        && (1..=12).contains(&item.len())
        && item.bytes().all(|ch| ch.is_ascii_digit())
}

async fn request(
    url: Url,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    let bytes = fetch_bytes(url, limit, cancel).await?;
    serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")
}

pub(super) async fn search(
    title: &str,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<Value>, &'static str> {
    let mut url = Url::parse(&format!("{BASE}/v1/objects")).expect("fixed URL");
    url.query_pairs_mut()
        .append_pair("collection", "aco")
        .append_pair("type", "dlts_book")
        .append_pair("searchTerm", title)
        .append_pair("rows", &limit.to_string());
    let reply = request(url, FEED_LIMIT, cancel).await?;
    let docs = reply["response"]["docs"]
        .as_array()
        .ok_or("invalid_catalog_response")?;
    let records = docs
        .iter()
        .filter_map(|row| {
            let id = label(&row["identifier"]).filter(|id| valid_id(id))?;
            Some((id, label(&row["title"])?))
        })
        .collect::<Vec<_>>();
    let mut items = Vec::new();
    for batch in records.chunks(3) {
        let requests = batch.iter().map(|&(id, title)| async move {
        let url = Url::parse(&format!("{BASE}/v1/books/{id}")).expect("validated id");
        let value = request(url, FEED_LIMIT, cancel).await.ok()?;
        let metadata = &value["metadata"];
        let authors = metadata["author"]["value"].as_array().into_iter().flatten()
            .filter_map(label).collect::<Vec<_>>();
        let language = label(&metadata["language_code"]["value"]);
        Some(json!({
            "source_id":"nyu_aco","source_name_ar":"المجموعات العربية على الإنترنت — جامعة نيويورك",
            "driver":"nyu_aco", "category":"heritage_manuscripts", "identifier":id,
            "title":title,"authors":authors,"languages":language.into_iter().collect::<Vec<_>>(),
            "page_count":metadata["page_count"]["value"].as_str().and_then(|s| s.parse::<u64>().ok()),
            "publication_date":label(&metadata["publication_date"]["value"]),
            "source_url":format!("https://sites.dlib.nyu.edu/viewer/books/{id}/1")
        }))
        });
        items.extend(join_all(requests).await.into_iter().flatten());
    }
    if cancel.is_cancelled() {
        return Err("cancelled");
    }
    if !docs.is_empty() && items.is_empty() {
        return Err("nyu_edition_metadata_unavailable");
    }
    Ok(items)
}

pub(super) async fn resolve(id: &str, cancel: &CancellationToken) -> Result<Value, &'static str> {
    if !valid_id(id) {
        return Err("invalid_catalog_query");
    }
    let url =
        Url::parse(&format!("{BASE}/presentation/books/{id}/manifest.json")).expect("validated id");
    let manifest = request(url, MANIFEST_LIMIT, cancel).await?;
    let files = pdf_renderings(&manifest, id);
    if files.is_empty() {
        return Err("book_download_unavailable");
    }
    Ok(
        json!({"state":"completed","source_id":"nyu_aco","driver":"nyu_aco","identifier":id,"files":files}),
    )
}

fn pdf_renderings(manifest: &Value, id: &str) -> Vec<Value> {
    manifest["rendering"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            if row["format"] != "application/pdf" {
                return None;
            }
            let mut url = Url::parse(label(&row["id"])?).ok()?;
            let (directory, name) = url.path().rsplit_once('/')?;
            if url.host_str() != Some("mc.dlib.nyu.edu")
                || !matches!(url.scheme(), "http" | "https")
                || !url.username().is_empty()
                || url.password().is_some()
                || url.port().is_some()
                || directory != format!("/files/books/{id}")
                || (name != format!("{id}_lo.pdf") && name != format!("{id}_hi.pdf"))
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return None;
            }
            let name = name.to_owned();
            url.set_scheme("https").ok()?;
            Some(json!({"filename":name,"format":"pdf","url":url.as_str()}))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_only_official_pdfs_for_the_selected_edition() {
        let m = json!({"rendering":[
            {"format":"application/pdf","id":"http://mc.dlib.nyu.edu/files/books/nyu_aco000001/nyu_aco000001_lo.pdf"},
            {"format":"application/pdf","id":"https://mc.dlib.nyu.edu/files/books/nyu_aco000002/nyu_aco000002_hi.pdf"},
            {"format":"application/pdf","id":"https://example.org/files/books/nyu_aco000001/nyu_aco000001_hi.pdf"}
        ]});
        let files = pdf_renderings(&m, "nyu_aco000001");
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0]["url"],
            "https://mc.dlib.nyu.edu/files/books/nyu_aco000001/nyu_aco000001_lo.pdf"
        );
    }
}
