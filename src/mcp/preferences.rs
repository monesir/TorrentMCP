use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;

const MAX_BYTES: u64 = 16 * 1024;

#[derive(Default)]
struct SavedPreferences {
    cache_mode: Option<&'static str>,
    rank_by: Option<&'static str>,
}

impl SavedPreferences {
    fn apply(&self, fields: &mut serde_json::Map<String, Value>) {
        if let Some(mode) = self.cache_mode {
            fields.entry("cache").or_insert_with(|| json!({"service":"torbox","mode":mode}));
        }
    }
}

fn preference_path() -> Option<PathBuf> {
    if let Some(directory) = std::env::var_os("TORRENTX_CONFIG_DIR") {
        return Some(PathBuf::from(directory).join("preferences.json"));
    }
    std::env::var_os("LOCALAPPDATA")
        .map(|directory| PathBuf::from(directory).join("TorrentX/preferences.json"))
}

async fn load(path: &Path) -> SavedPreferences {
    let Some(file) = tokio::fs::File::open(path).await.ok() else {
        return SavedPreferences::default();
    };
    let mut bytes = Vec::new();
    if file.take(MAX_BYTES + 1).read_to_end(&mut bytes).await.is_err() || bytes.len() as u64 > MAX_BYTES {
        return SavedPreferences::default();
    }
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    let value: Value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
    SavedPreferences {
        cache_mode: match value["cache_mode"].as_str() {
            Some("prefer") => Some("prefer"),
            Some("only") => Some("only"),
            Some("off") => Some("off"),
            _ => None,
        },
        rank_by: match value["rank_by"].as_str() {
            Some("quality") => Some("quality"),
            Some("size") => Some("size"),
            _ => None,
        },
    }
}

pub(super) async fn apply_to_search(tool: &str, arguments: &mut Value) -> Option<&'static str> {
    if !matches!(tool, "search" | "search_start" | "search_page") {
        return None;
    }
    let fields = arguments.as_object_mut()?;
    if fields.contains_key("cursor") {
        return None;
    }
    let path = preference_path()?;
    let saved = load(&path).await;
    saved.apply(fields);
    saved.rank_by
}

pub(super) fn annotate_search(report: &mut Value, rank_by: Option<&str>) {
    if let Some(rank_by) = rank_by {
        report["preferences"] = json!({"rank_by":rank_by});
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_only_recognized_preferences_and_ignores_invalid_documents() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("preferences.json");
        assert!(load(&path).await.cache_mode.is_none());
        tokio::fs::write(&path, br#"{"cache_mode":"only","rank_by":"size","extra":"ignored"}"#).await.unwrap();
        let saved = load(&path).await;
        assert_eq!((saved.cache_mode, saved.rank_by), (Some("only"), Some("size")));
        let mut fields = serde_json::Map::new();
        saved.apply(&mut fields);
        assert_eq!(fields["cache"], json!({"service":"torbox","mode":"only"}));
        let override_cache = json!({"service":"torbox","mode":"off"});
        fields.insert("cache".into(), override_cache.clone());
        saved.apply(&mut fields);
        assert_eq!(fields["cache"], override_cache);
        tokio::fs::write(&path, br#"{"cache_mode":"sometimes","rank_by":"quality"}"#).await.unwrap();
        let saved = load(&path).await;
        assert_eq!((saved.cache_mode, saved.rank_by), (None, Some("quality")));
        tokio::fs::write(&path, b"{ size").await.unwrap();
        assert!(load(&path).await.rank_by.is_none());
        tokio::fs::write(&path, vec![b' '; MAX_BYTES as usize + 1]).await.unwrap();
        assert!(load(&path).await.cache_mode.is_none());
    }
}
