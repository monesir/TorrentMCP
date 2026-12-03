//! Default category routing must not expand an explicit source choice.
use async_trait::async_trait;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;
use torrent_search::{
    SearchEngine, SearchError, SearchLimits, SearchRequest, SearchSource, SourceDescriptor,
    SourceOutcome, SourceScope, SourceStatus, TorrentReference, engine::empty_outcome,
};

type Calls = Arc<Mutex<Vec<(String, String)>>>;

struct RecordingSource {
    descriptor: SourceDescriptor,
    calls: Calls,
}

#[async_trait]
impl SearchSource for RecordingSource {
    fn descriptor(&self) -> &SourceDescriptor {
        &self.descriptor
    }

    async fn search(
        &self,
        request: &SearchRequest,
        _: &SearchLimits,
        _: CancellationToken,
    ) -> SourceOutcome {
        self.calls
            .lock()
            .unwrap()
            .push((self.descriptor.id.clone(), request.category.clone()));
        empty_outcome(&self.descriptor.id, SourceStatus::Completed, None)
    }

    async fn resolve(
        &self,
        _: &str,
        _: &SearchLimits,
        _: CancellationToken,
    ) -> Result<TorrentReference, SearchError> {
        unreachable!("Source selection does not resolve or inspect torrents")
    }
}

fn source(id: &str, scope: SourceScope, categories: &[&str]) -> SourceDescriptor {
    SourceDescriptor {
        id: id.into(),
        name: id.into(),
        site_url: "https://example.org".into(),
        categories: categories.iter().map(|value| (*value).into()).collect(),
        resolves_http: false,
        scope,
        language: None,
        alternate_of: None,
        retired: None,
    }
}

fn engine(descriptors: Vec<SourceDescriptor>) -> (SearchEngine, Calls) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sources = descriptors
        .into_iter()
        .map(|descriptor| {
            Arc::new(RecordingSource {
                descriptor,
                calls: calls.clone(),
            }) as Arc<dyn SearchSource>
        })
        .collect();
    (
        SearchEngine::new(sources, SearchLimits::default()).unwrap(),
        calls,
    )
}

fn request(category: &str, ids: &[&str]) -> SearchRequest {
    SearchRequest {
        query: "controlled selection".into(),
        category: category.into(),
        sources: ids.iter().map(|id| (*id).into()).collect(),
    }
}

#[tokio::test]
async fn anime_defaults_select_specialists_and_general_sites_with_an_anime_filter() {
    let mut retired = source("retired", SourceScope::Anime, &["all"]);
    retired.retired = Some("controlled retirement".into());
    let mut regional = source("regional", SourceScope::Anime, &["all"]);
    regional.language = Some("zh".into());
    let mut alternate = source("alternate", SourceScope::Anime, &["all"]);
    alternate.alternate_of = Some("anime_specialist".into());
    let (engine, calls) = engine(vec![
        source("unclassified", SourceScope::General, &["all"]),
        source("anime_general", SourceScope::General, &["all", "anime"]),
        source("anime_specialist", SourceScope::Anime, &["all"]),
        source("movies", SourceScope::Movies, &["all", "anime"]),
        source("adult", SourceScope::Adult, &["all", "anime"]),
        retired,
        regional,
        alternate,
    ]);
    let report = engine
        .search(request("anime", &[]), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        report
            .sources
            .iter()
            .map(|s| s.source_id.as_str())
            .collect::<Vec<_>>(),
        ["anime_general", "anime_specialist"]
    );
    assert!(!report.partial);
    let mut calls = calls.lock().unwrap().clone();
    calls.sort();
    assert_eq!(
        calls,
        [
            ("anime_general".into(), "anime".into()),
            ("anime_specialist".into(), "all".into())
        ]
    );
    assert_eq!(report.sources[1].queried_category.as_deref(), Some("all"));
}

#[tokio::test]
async fn explicit_ids_are_exact_and_can_include_sources_outside_the_defaults() {
    let mut retired = source("retired", SourceScope::Anime, &["all"]);
    retired.retired = Some("controlled retirement".into());
    let (engine, calls) = engine(vec![
        source("unclassified", SourceScope::General, &["all"]),
        source("other_anime", SourceScope::Anime, &["all"]),
        retired,
    ]);
    let report = engine
        .search(
            request("anime", &["unclassified", "retired"]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        report
            .sources
            .iter()
            .map(|s| s.source_id.as_str())
            .collect::<Vec<_>>(),
        ["retired", "unclassified"]
    );
    assert_eq!(calls.lock().unwrap().len(), 2);
    assert!(
        report
            .sources
            .iter()
            .all(|s| s.queried_category.as_deref() == Some("all"))
    );
}

#[tokio::test]
async fn unknown_ids_fail_before_any_registered_source_is_queried() {
    let (engine, calls) = engine(vec![source("available", SourceScope::Anime, &["all"])]);
    let error = engine
        .search(
            request("anime", &["available", "not_registered"]),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Unknown source: not_registered"));
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn absent_category_matches_do_not_trigger_an_implicit_search_of_all_sites() {
    let (engine, calls) = engine(vec![source("unclassified", SourceScope::General, &["all"])]);
    let error = engine
        .search(request("anime", &[]), CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("name sources explicitly"));
    assert!(calls.lock().unwrap().is_empty());
    let report = engine
        .search(request("all", &[]), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(report.sources.len(), 1);
}

#[test]
fn general_sites_need_the_requested_filter_for_every_supported_category() {
    let general = source(
        "general",
        SourceScope::General,
        &["all", "movies", "tv", "books", "pictures"],
    );
    for category in [
        "anime", "games", "movies", "tv", "music", "software", "books", "pictures",
    ] {
        assert_eq!(
            general.selected_by_default(category),
            general.categories.iter().any(|value| value == category),
            "{category}"
        );
    }
    assert!(general.selected_by_default("all"));
    assert!(source("anime", SourceScope::Anime, &["all"]).selected_by_default("anime"));
    assert!(source("video", SourceScope::Video, &["all"]).selected_by_default("tv"));
    assert!(source("video", SourceScope::Video, &["all"]).selected_by_default("movies"));
}
