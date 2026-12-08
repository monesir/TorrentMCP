use super::{archive_collection, normalize_recording_query};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::OnceLock;

const RECORDINGS: &str = include_str!("../../../resources/historic-arabic-recordings.json");
static INDEX: OnceLock<Result<Index, serde_json::Error>> = OnceLock::new();

#[derive(Deserialize)]
struct Index {
    jukebox: Vec<Recording>,
    collector_discs: Vec<Recording>,
}

#[derive(Deserialize)]
struct Recording {
    identifier: String,
    title: String,
    artist: String,
}

#[derive(Clone, Copy)]
pub(super) enum Collection {
    Jukebox,
    CollectorDiscs,
}

impl Collection {
    pub(super) fn from_source(id: &str) -> Option<Self> {
        match id {
            "arabic-national-jukebox" => Some(Self::Jukebox),
            "arabic-collector-78s" => Some(Self::CollectorDiscs),
            _ => None,
        }
    }

    fn recordings(self) -> Result<&'static [Recording], &'static str> {
        let index = INDEX
            .get_or_init(|| serde_json::from_str(RECORDINGS))
            .as_ref()
            .map_err(|_| "invalid_historic_arabic_index")?;
        Ok(match self {
            Self::Jukebox => &index.jukebox,
            Self::CollectorDiscs => &index.collector_discs,
        })
    }

    fn archive_collection(self) -> &'static str {
        match self {
            Self::Jukebox => "hessel-digital-library",
            Self::CollectorDiscs => "78rpm",
        }
    }

    pub(super) fn matches_item(self, metadata: &Value, id: &str) -> bool {
        archive_collection(metadata, self.archive_collection())
            && self
                .recordings()
                .is_ok_and(|items| items.iter().any(|row| row.identifier == id))
    }

    pub(super) fn search(
        self,
        query: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Value, &'static str> {
        let (source_id, provenance) = match self {
            Self::Jukebox => (
                "arabic-national-jukebox",
                "https://www.loc.gov/collections/national-jukebox/",
            ),
            Self::CollectorDiscs => ("arabic-collector-78s", "https://archive.org/details/78rpm"),
        };
        let query = query.map(normalize_recording_query);
        let matches = self
            .recordings()?
            .iter()
            .filter(|row| {
                query.as_ref().is_none_or(|query| {
                    [&row.title, &row.artist, &row.identifier]
                        .into_iter()
                        .any(|field| normalize_recording_query(field).contains(query))
                })
            })
            .collect::<Vec<_>>();
        let total = matches.len();
        let releases: Vec<_> = matches
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|row| {
                json!({
                    "identifier":row.identifier,"title":row.title,"artist":row.artist,
                    "source_url":format!("https://archive.org/details/{}",row.identifier)
                })
            })
            .collect();
        let next = offset.saturating_add(releases.len());
        Ok(json!({
            "state":"completed","backend":"internet_archive","source_id":source_id,
            "metadata_source":provenance,"total_candidates":total,"offset":offset,
            "next_offset":(next < total).then_some(next),"releases":releases
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jukebox_preserves_arabic_titles_and_distinct_takes() {
        let collection = Collection::Jukebox;
        let first = collection.search(None, 0, 20).unwrap();
        assert_eq!(first["total_candidates"], 62);
        assert_eq!(first["next_offset"], 20);
        let arabic = collection.search(Some("تحَيّرت والرحمن"), 0, 10).unwrap();
        assert_eq!(arabic["total_candidates"], 2);
        assert_ne!(
            arabic["releases"][0]["identifier"],
            arabic["releases"][1]["identifier"]
        );
    }

    #[test]
    fn archive_resolution_requires_both_exact_membership_and_expected_host_collection() {
        let id = "loc-jukebox-25824-boulboul-naga";
        let valid = json!({"collection":["78rpm","hessel-digital-library"]});
        assert!(Collection::Jukebox.matches_item(&valid, id));
        assert!(!Collection::CollectorDiscs.matches_item(&valid, id));
        assert!(!Collection::Jukebox.matches_item(&valid, "loc-jukebox-unindexed"));
        assert!(!Collection::Jukebox.matches_item(&json!({"collection":["78rpm"]}), id));
    }
}
