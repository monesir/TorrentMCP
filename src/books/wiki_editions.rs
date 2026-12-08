//! Edition-language metadata for Wikisource pages. The wiki's interface language
//! is not evidence of a particular edition's language.
use super::catalog::{fetch_bytes, label};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_BYTES: usize = 2 * 1024 * 1024;

pub(super) async fn lookup(
    hits: &[Value],
    cancel: &CancellationToken,
) -> Result<BTreeMap<String, (String, Vec<String>)>, &'static str> {
    let titles = hits
        .iter()
        .filter_map(|hit| label(&hit["title"]))
        .map(|title| title.split('/').next().unwrap_or(title))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if titles.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut url = Url::parse("https://ar.wikisource.org/w/api.php").expect("fixed URL");
    url.query_pairs_mut()
        .append_pair("action", "query")
        .append_pair("prop", "pageprops")
        .append_pair("ppprop", "wikibase_item")
        .append_pair("titles", &titles.join("|"))
        .append_pair("format", "json")
        .append_pair("formatversion", "2");
    let pages = read(url, cancel).await?;
    let by_title = pages["query"]["pages"]
        .as_array()
        .ok_or("invalid_catalog_response")?
        .iter()
        .filter_map(|page| {
            let id = label(&page["pageprops"]["wikibase_item"]).filter(|id| is_entity_id(id))?;
            Some((label(&page["title"])?, id))
        })
        .collect::<Vec<_>>();
    let entity_ids = by_title.iter().map(|(_, id)| *id).collect::<BTreeSet<_>>();
    if entity_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let editions = claims(&entity_ids, cancel).await?;
    let languages = entity_ids
        .iter()
        .flat_map(|id| edition_languages(&editions[*id]))
        .collect::<BTreeSet<_>>();
    let mut codes = BTreeMap::new();
    for (id, code) in [("Q13955", "ara"), ("Q1860", "eng"), ("Q150", "fre")] {
        codes.insert(id.to_owned(), code.to_owned());
    }
    let lookup_ids = languages
        .into_iter()
        .filter(|id| !codes.contains_key(*id))
        .collect::<BTreeSet<_>>();
    if !lookup_ids.is_empty() {
        let other = claims(&lookup_ids, cancel).await?;
        for id in lookup_ids {
            let code = other[id]["claims"]["P219"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|statement| label(&statement["mainsnak"]["datavalue"]["value"]))
                .find(|code| super::catalog::validate_language(code).is_ok());
            if let Some(code) = code {
                codes.insert(id.to_owned(), code.to_owned());
            }
        }
    }
    Ok(by_title
        .into_iter()
        .filter_map(|(title, id)| {
            let languages = edition_languages(&editions[id])
                .into_iter()
                .filter_map(|id| codes.get(id).cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            (!languages.is_empty()).then(|| (title.to_owned(), (id.to_owned(), languages)))
        })
        .collect())
}

fn edition_languages(item: &Value) -> Vec<&str> {
    item["claims"]["P407"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|statement| statement["rank"] != "deprecated")
        .filter_map(|statement| label(&statement["mainsnak"]["datavalue"]["value"]["id"]))
        .filter(|id| is_entity_id(id))
        .take(8)
        .collect()
}

fn is_entity_id(id: &str) -> bool {
    id.strip_prefix('Q').is_some_and(|number| {
        (1..=15).contains(&number.len()) && number.bytes().all(|value| value.is_ascii_digit())
    })
}

async fn claims(ids: &BTreeSet<&str>, cancel: &CancellationToken) -> Result<Value, &'static str> {
    let mut entities = serde_json::Map::new();
    let ids: Vec<_> = ids.iter().copied().collect();
    for batch in ids.chunks(25) {
        let mut url = Url::parse("https://www.wikidata.org/w/api.php").expect("fixed URL");
        url.query_pairs_mut()
            .append_pair("action", "wbgetentities")
            .append_pair("props", "claims")
            .append_pair("ids", &batch.join("|"))
            .append_pair("format", "json");
        let mut response = read(url, cancel).await?;
        let batch = response["entities"]
            .as_object_mut()
            .ok_or("invalid_catalog_response")?;
        entities.append(batch);
    }
    Ok(Value::Object(entities))
}

async fn read(url: Url, cancel: &CancellationToken) -> Result<Value, &'static str> {
    let bytes = fetch_bytes(url, MAX_BYTES, cancel).await?;
    serde_json::from_slice(&bytes).map_err(|_| "invalid_catalog_response")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn reads_only_active_language_claims_on_the_edition() {
        let en = json!({"mainsnak":{"datavalue":{"value":{"id":"Q1860"}}}});
        let ar = json!({"rank":"deprecated","mainsnak":{"datavalue":{"value":{"id":"Q13955"}}}});
        assert_eq!(
            edition_languages(&json!({"claims":{"P407":[en,ar]}})),
            ["Q1860"]
        );
        assert!(edition_languages(&json!({"pagelanguage":"ar"})).is_empty());
    }
}
