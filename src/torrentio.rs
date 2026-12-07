//! Apply the native release predicates to Torrentio claims before limiting or
//! registering stream IDs. Resolver URLs remain private IPC throughout.
use crate::{
    SearchError, SearchResult, SourceObservation, TorrentReference,
    analysis::{
        AnalysisRequest, CriterionEvaluation, CriterionState, Eligibility, ReleaseConstraints,
        SearchTarget, evaluate_movie_identity,
        filters::{FilterSummary, evaluate_release, validate_filters},
    },
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MovieIdentity {
    title: String,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    year: Option<u16>,
}

pub(crate) const SERVICES: &[&str] = &[
    "realdebrid",
    "premiumize",
    "alldebrid",
    "debridlink",
    "easydebrid",
    "offcloud",
    "torbox",
    "putio",
    "highway",
];

#[derive(Debug, Clone, Default)]
pub(crate) struct TorrentioFilters {
    pub release: ReleaseConstraints,
    pub cached_only: bool,
    pub services: Vec<String>,
    pub transports: Vec<String>,
    movie: Option<AnalysisRequest>,
}

impl TorrentioFilters {
    pub fn parse(mut value: Value) -> Result<Self, SearchError> {
        let invalid = || {
            SearchError::InvalidRequest("Use valid Torrentio filters: cached_only boolean, canonical services/transports and release conditions".into())
        };
        let object = value.as_object_mut().ok_or_else(invalid)?;
        let cached_only = match object.remove("cached_only") {
            None => false,
            Some(Value::Bool(v)) => v,
            _ => return Err(invalid()),
        };
        let services: Vec<String> =
            serde_json::from_value(object.remove("services").unwrap_or(json!([])))
                .map_err(|_| invalid())?;
        let transports: Vec<String> =
            serde_json::from_value(object.remove("transports").unwrap_or(json!([])))
                .map_err(|_| invalid())?;
        let movie = if let Some(value) = object.remove("movie_identity") {
            let identity: MovieIdentity = serde_json::from_value(value).map_err(|_| invalid())?;
            let request = AnalysisRequest {
                target: SearchTarget {
                    title: identity.title,
                    aliases: identity.aliases,
                    year: identity.year,
                    ..SearchTarget::default()
                },
                ..AnalysisRequest::default()
            };
            request.validate()?;
            Some(request)
        } else {
            None
        };
        if services.len() > SERVICES.len()
            || services.iter().any(|s| !SERVICES.contains(&s.as_str()))
            || transports.len() > 2
            || transports
                .iter()
                .any(|s| !["debrid", "p2p"].contains(&s.as_str()))
            || (!transports.is_empty()
                && !transports.iter().any(|s| s == "debrid")
                && (cached_only || !services.is_empty()))
        {
            return Err(invalid());
        }
        let release = serde_json::from_value::<ReleaseConstraints>(value).map_err(|_| invalid())?;
        validate_filters(&release)?;
        Ok(Self {
            release,
            cached_only,
            services,
            transports,
            movie,
        })
    }

    pub fn requires_movie(&self) -> bool {
        self.movie.is_some()
    }

    fn evaluations(&self, stream: &Value) -> Vec<CriterionEvaluation> {
        let mut criteria = Vec::new();
        for (field, values) in [("service", &self.services), ("transport", &self.transports)] {
            if values.is_empty() {
                continue;
            }
            let state = match stream[field].as_str() {
                Some(value) if values.iter().any(|s| s == value) => CriterionState::Match,
                Some(_) => CriterionState::Mismatch,
                None if field == "service" && stream["transport"] == "p2p" => {
                    CriterionState::Mismatch
                }
                None => CriterionState::Unknown,
            };
            criteria.push(CriterionEvaluation {
                field: field.into(),
                state,
                reason_code: format!("{field}_filter"),
                expected: json!(values),
                observed: stream[field].clone(),
            });
        }
        if self.cached_only {
            let state = if stream["transport"] == "p2p" {
                CriterionState::Mismatch
            } else if stream["cache_status"] == "claimed_cached" && stream["transport"] == "debrid"
            {
                CriterionState::Match
            } else {
                CriterionState::Unknown
            };
            criteria.push(CriterionEvaluation {
                field: "cached_only".into(),
                state,
                reason_code: "torrentio_cache_claim_not_live_check".into(),
                expected: json!(true),
                observed: stream["cache_status"].clone(),
            });
        }
        criteria
    }
}

pub(crate) fn filter_schema() -> Value {
    let mut schema = crate::analysis::filters::schema();
    schema["properties"]["cached_only"] = json!({"type":"boolean","default":false,"description":"Only debrid results marked cached by Torrentio. This does not resolve a URL or guarantee current provider readiness; unknown and download links are omitted."});
    schema["properties"]["services"] = json!({"type":"array","items":{"type":"string","enum":SERVICES},"description":"Allowed debrid services among the configured addon's returned results; does not activate accounts or change keys."});
    schema["properties"]["transports"] =
        json!({"type":"array","items":{"type":"string","enum":["debrid","p2p"]}});
    schema["properties"]["movie_identity"] = json!({
        "type":"object","description":"Movie-only filter using release name evidence. Omit to use the IMDb catalog alone. A missing year is allowed, an explicitly conflicting year is excluded.",
        "properties":{"title":{"type":"string","minLength":1,"maxLength":512},
            "aliases":{"type":"array","maxItems":32,"items":{"type":"string","minLength":1,"maxLength":512}},
            "year":{"type":"integer","minimum":1880,"maximum":2100}},
        "required":["title"],"additionalProperties":false
    });
    schema
}

fn search_result(stream: &Value) -> Result<SearchResult, SearchError> {
    let invalid = || SearchError::Runtime("Invalid Torrentio candidate metadata".into());
    let title = stream["title"].as_str().ok_or_else(invalid)?;
    // The subtitle/size/seeder display is not part of a release's source label.
    let mut labels: Vec<&str> = title
        .lines()
        .filter(|line| !line.contains(['👤', '💾', '⚙']))
        .collect();
    if let Some(filename) = stream["filename"].as_str() {
        labels.push(filename);
    }
    let metadata = labels.join(" ");
    let sizes = if let Some(size) = stream["size_bytes"].as_u64() {
        vec![Some(size)]
    } else if let (Some(min), Some(max)) = (
        stream["size_bytes_range"]["min"].as_u64(),
        stream["size_bytes_range"]["max"].as_u64(),
    ) {
        if min > max {
            return Err(invalid());
        }
        vec![Some(min), Some(max)]
    } else {
        vec![None]
    };
    let observations = sizes
        .into_iter()
        .map(|size| SourceObservation {
            source_id: "torrentio".into(),
            title: metadata.clone(),
            raw_title: None,
            site_url: "https://torrentio.strem.fun".into(),
            description_url: None,
            size_bytes: size,
            seeders: stream["seeders"].as_u64(),
            leechers: None,
            published_unix: None,
            observed_at_unix: 0,
        })
        .collect();
    let reference: TorrentReference =
        serde_json::from_value(stream["reference"].clone()).map_err(|_| invalid())?;
    Ok(SearchResult {
        title: title.into(),
        reference,
        observations,
    })
}

pub(crate) fn filter_candidates(
    data: Value,
    filters: TorrentioFilters,
    limit: usize,
    cancel: CancellationToken,
) -> Result<Value, SearchError> {
    let values = data["streams"]
        .as_array()
        .ok_or_else(|| SearchError::Runtime("Invalid Torrentio candidate list".into()))?;
    let mut selected = Vec::new();
    let mut summary = FilterSummary::default();
    for candidate in values {
        if cancel.is_cancelled() {
            return Err(SearchError::Runtime("Stream filtering cancelled".into()));
        }
        let stream = &candidate["stream"];
        let result = search_result(stream)?;
        let (_, mut evaluations, analysis) = evaluate_release(&result, &filters.release);
        evaluations.extend(filters.evaluations(stream));
        if let Some(movie) = &filters.movie {
            let title = result.title.lines()
                .find(|line| !line.trim().is_empty() && !line.contains(['👤', '💾', '⚙']))
                .or_else(|| stream["filename"].as_str())
                .unwrap_or_default();
            let mut identity = result.clone();
            identity.title = title.to_owned();
            identity.observations.truncate(1);
            identity.observations[0].title = title.to_owned();
            evaluations.extend(evaluate_movie_identity(&identity, movie));
        }
        let eligibility = crate::analysis::filters::eligibility(&evaluations);
        summary.observe(eligibility);
        if eligibility != Eligibility::Eligible || selected.len() == limit {
            continue;
        }
        let mut stream = stream.clone();
        stream["eligibility"] = json!(eligibility);
        stream["filter_evaluations"] = json!(evaluations);
        stream["claimed"] = json!({"format":analysis.source_format,"release_source":analysis.release_source,"resolution":analysis.resolution,"video_codec":analysis.video_codec});
        selected.push(json!({"stream":stream,"url":candidate["url"]}));
    }
    summary.returned = selected.len();
    let mut registration = json!({"schema_version":1,"operation":"register_streams","streams":selected,
        "metadata":{"media_type":data["media_type"],"id":data["id"],"total":data["total"],"skipped":data["skipped"],"limited":summary.matched>summary.returned,"filter_summary":summary}});
    if let Some(indexers) = data.get("indexers") {
        registration["metadata"]["indexers"] = indexers.clone();
        registration["metadata"]["partial"] = data["partial"].clone();
        registration["metadata"]["merged_count"] = data["merged_count"].clone();
    }
    Ok(registration)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn candidate(title: &str, cached: bool, service: Option<&str>, size: Option<u64>) -> Value {
        json!({"url":service.map(|_| "https://torrentio.strem.fun/resolve/torbox/private-token/hash/null/1/file.mkv"),"stream":{
            "title":title,"name":"Torrentio","transport":if service.is_some(){"debrid"}else{"p2p"},"service":service,
            "cache_status":if cached{"claimed_cached"}else{"unknown"},"size_bytes":size,
            "reference":{"kind":"magnet","uri":format!("magnet:?xt=urn:btih:{}","a".repeat(40)),"info_hash_v1":"a".repeat(40)}
        }})
    }
    #[test]
    fn cache_service_and_release_conditions_combine_before_the_result_limit() {
        let filters=TorrentioFilters::parse(json!({"cached_only":true,"services":["torbox"],"formats":["remux"],"release_sources":["bluray"],"size":{"gt":"20 GB"}})).unwrap();
        let data = json!({"total":6,"streams":[
            candidate("Film BluRay REMUX",false,Some("torbox"),Some(25_000_000_000)),
            candidate("Film BluRay REMUX",true,Some("realdebrid"),Some(25_000_000_000)),
            candidate("Film BluRay REMUX",false,None,Some(25_000_000_000)),
            candidate("Film BluRay BDRip",true,Some("torbox"),Some(80_000_000_000)),
            candidate("Film BluRay REMUX Chosen",true,Some("torbox"),Some(25_000_000_000)),
            candidate("Film BluRay REMUX Alternative",true,Some("torbox"),Some(26_000_000_000))
        ]});
        let result = filter_candidates(data, filters, 1, CancellationToken::new()).unwrap();
        assert_eq!(result["streams"].as_array().unwrap().len(), 1);
        assert_eq!(
            result["streams"][0]["stream"]["title"],
            "Film BluRay REMUX Chosen"
        );
        assert_eq!(
            result["metadata"]["filter_summary"],
            json!({"input":6,"matched":2,"uncertain":1,"excluded":3,"returned":1})
        );
        assert_eq!(result["metadata"]["limited"], true);
    }

    #[test]
    fn optional_movie_identity_checks_remakes_and_aliases_before_limiting() {
        let filters = TorrentioFilters::parse(json!({"movie_identity":{
            "title":"Demolition","aliases":["Zerstörung"],"year":2016
        }})).unwrap();
        let data = json!({"total":5,"streams":[
            candidate("Demolition.1993.1080p", true, Some("torbox"), None),
            candidate("Demolition.Man.2016.1080p", true, Some("torbox"), None),
            candidate("Different.Film.2016.1080p", true, Some("torbox"), None),
            candidate("Zerstörung.2016.1080p", true, Some("torbox"), None),
            candidate("Demolition.1080p", true, Some("torbox"), None)
        ]});
        let result = filter_candidates(data, filters, 1, CancellationToken::new()).unwrap();
        assert_eq!(result["streams"][0]["stream"]["title"], "Zerstörung.2016.1080p");
        assert_eq!(result["metadata"]["filter_summary"],
            json!({"input":5,"matched":2,"uncertain":1,"excluded":2,"returned":1}));
    }
    #[test]
    fn an_interval_overlapping_the_requested_size_is_unknown_not_a_match() {
        let mut item = candidate("Film BluRay REMUX", true, Some("torbox"), None);
        item["stream"]["size_bytes_range"] =
            json!({"min":21_469_467_770u64,"max":21_480_205_190u64});
        let data = json!({"streams":[item]});
        let filters = TorrentioFilters::parse(json!({"size":{"gt":"20 GiB"}})).unwrap();
        let result = filter_candidates(data, filters, 30, CancellationToken::new()).unwrap();
        assert!(result["streams"].as_array().unwrap().is_empty());
        assert_eq!(result["metadata"]["filter_summary"]["uncertain"], 1);
    }
    #[test]
    fn invalid_and_impossible_filters_fail_before_discovery() {
        for value in [
            json!({"cached_only":"true"}),
            json!({"services":["made-up"]}),
            json!({"transports":["http"]}),
            json!({"cached_only":true,"transports":["p2p"]}),
            json!({"services":["torbox"],"transports":["p2p"]}),
            json!({"unknown_field":true}),
            json!({"size":{"gt":"30GB","lt":"20GB"}}),
        ] {
            assert!(TorrentioFilters::parse(value.clone()).is_err(), "{value}");
        }
    }
    #[test]
    fn cache_filter_is_a_claim_check_and_does_not_use_availability_or_size_as_a_substitute() {
        let filters = TorrentioFilters::parse(json!({"cached_only":true})).unwrap();
        let mut item = candidate(
            "Film BluRay REMUX",
            false,
            Some("realdebrid"),
            Some(90_000_000_000),
        );
        item["stream"]["seeders"] = json!(9999);
        let result = filter_candidates(
            json!({"streams":[item]}),
            filters,
            30,
            CancellationToken::new(),
        )
        .unwrap();
        assert!(result["streams"].as_array().unwrap().is_empty());
        assert_eq!(result["metadata"]["filter_summary"]["uncertain"], 1);
    }
}
