//! Search the CompMusic corpus by Arabic title, transliteration or nawba.
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::OnceLock;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

pub(super) const ID: &str = "arabandalusian";
pub(super) const LICENSE: &str = "https://creativecommons.org/licenses/by-nc/4.0/";
pub(super) const LICENSE_SOURCE: &str = "https://zenodo.org/records/1291776";
const METADATA_SOURCE: &str = "https://zenodo.org/records/1299215";
const RECORDINGS: &str = include_str!("../../../resources/andalusian-recordings.json");
static INDEX: OnceLock<Result<Vec<Recording>, serde_json::Error>> = OnceLock::new();

#[derive(Deserialize)]
struct Recording {
    identifier: String,
    title: String,
    transliteration: String,
    nawbas: Vec<String>,
}

fn recordings() -> Result<&'static [Recording], &'static str> {
    INDEX
        .get_or_init(|| serde_json::from_str(RECORDINGS))
        .as_ref()
        .map(Vec::as_slice)
        .map_err(|_| "invalid_andalusian_recording_index")
}

pub(super) fn includes(identifier: &str) -> bool {
    recordings().is_ok_and(|rows| rows.iter().any(|row| row.identifier == identifier))
}

fn normalize(text: &str) -> String {
    let folded: String = text
        .nfkd()
        .filter(|ch| !is_combining_mark(*ch) && *ch != 'ـ')
        .flat_map(char::to_lowercase)
        .map(|ch| match ch {
            'ى' => 'ي',
            ch if ch.is_alphanumeric() => ch,
            _ => ' ',
        })
        .collect();
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn search(
    query: Option<&str>,
    offset: usize,
    limit: usize,
) -> Result<Value, &'static str> {
    let query = query.map(normalize);
    let selected: Vec<_> = recordings()?
        .iter()
        .filter(|row| {
            query.as_ref().is_none_or(|query| {
                [&row.title, &row.transliteration, &row.identifier]
                    .into_iter()
                    .chain(row.nawbas.iter())
                    .any(|field| normalize(field).contains(query))
            })
        })
        .collect();
    let total = selected.len();
    let rows: Vec<_> = selected
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|row| {
            json!({
                "identifier":row.identifier,"title":row.title,"transliteration":row.transliteration,
                "nawbas":row.nawbas,"license_claim":LICENSE,"license_source":LICENSE_SOURCE,
                "source_url":format!("https://archive.org/details/{}",row.identifier)
            })
        })
        .collect();
    let next = offset.saturating_add(rows.len());
    Ok(
        json!({"state":"completed","backend":"internet_archive","source_id":ID,
        "metadata_source":METADATA_SOURCE,"total_candidates":total,"offset":offset,
        "next_offset":(next < total).then_some(next),"releases":rows}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arabic_and_romanized_names_resolve_to_the_same_recording() {
        let id = "BrihiOrchestra_RTM1960s_DarjIstihlal";
        assert!(includes(id));
        assert!(!includes("NotInTheLicensedCorpus"));
        for query in ["دَرْج الاستهلال", "darij al-istihlal"] {
            let rows = search(Some(query), 0, 20).unwrap();
            assert!(
                rows["releases"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["identifier"] == id)
            );
        }
        let all = search(None, 0, 20).unwrap();
        assert_eq!(all["total_candidates"], 157);
        assert_eq!(all["next_offset"], 20);
    }
}
