pub mod limetorrents;
pub mod native;
pub mod qbit;
pub(crate) mod search_warp;

use crate::{
    SearchError, SearchLimits, SearchRequest, SearchResult, SourceDescriptor, SourceReport,
    TorrentReference,
};
use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct SourceOutcome {
    pub report: SourceReport,
    pub results: Vec<SearchResult>,
}

pub struct SearchPage {
    pub results: Vec<SearchResult>,
    pub has_more: bool,
    pub search_route: Option<String>,
}

/// A native Rust source implements the same contract as a qBittorrent adapter.
#[async_trait]
pub trait SearchSource: Send + Sync {
    fn descriptor(&self) -> &SourceDescriptor;
    fn supports_pages(&self) -> bool {
        false
    }
    async fn search_page(
        &self,
        _request: &SearchRequest,
        _page: u32,
    ) -> Result<SearchPage, SearchError> {
        Err(SearchError::InvalidRequest(
            "This source does not support continued pages".into(),
        ))
    }
    async fn search(
        &self,
        request: &SearchRequest,
        limits: &SearchLimits,
        cancellation: CancellationToken,
    ) -> SourceOutcome;
    async fn resolve(
        &self,
        uri: &str,
        limits: &SearchLimits,
        cancellation: CancellationToken,
    ) -> Result<TorrentReference, SearchError>;
}
