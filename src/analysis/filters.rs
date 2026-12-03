//! Shared strict release filters for native search and Torrentio discovery.
use super::*;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ByteSize {
    Bytes(u64),
    Human(String),
}

impl ByteSize {
    pub fn bytes(&self) -> Result<u64, SearchError> {
        self.integer_boundary().map(|(bytes, _)| bytes)
    }

    fn integer_boundary(&self) -> Result<(u64, bool), SearchError> {
        let invalid = || {
            SearchError::InvalidRequest("Use integer bytes or a size such as 20 GB / 20 GiB (B, KB, MB, GB, TB; KiB, MiB, GiB, TiB)".into())
        };
        let value = match self {
            Self::Bytes(value) => return Ok((*value, false)),
            Self::Human(value) => value,
        };
        static SIZE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^([0-9]+)(?:\.([0-9]{1,6}))?\s*(B|[KMGT]i?B)$").unwrap()
        });
        if value.len() > 64 {
            return Err(invalid());
        }
        let found = SIZE.captures(value.trim()).ok_or_else(invalid)?;
        let whole = found[1].parse::<u128>().map_err(|_| invalid())?;
        let fraction = found.get(2).map_or("", |v| v.as_str());
        let scale = 10u128.pow(fraction.len() as u32);
        let fraction = if fraction.is_empty() {
            0
        } else {
            fraction.parse::<u128>().map_err(|_| invalid())?
        };
        let unit = found[3].to_ascii_lowercase();
        let power = match unit.as_bytes()[0] {
            b'k' => 1,
            b'm' => 2,
            b'g' => 3,
            b't' => 4,
            _ => 0,
        };
        let multiplier = if unit.contains('i') {
            1024u128
        } else {
            1000u128
        }
        .pow(power);
        let numerator = whole
            .checked_mul(scale)
            .and_then(|v| v.checked_add(fraction))
            .and_then(|v| v.checked_mul(multiplier))
            .ok_or_else(invalid)?;
        let floor = u64::try_from(numerator / scale).map_err(|_| invalid())?;
        Ok((floor, numerator % scale != 0))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SizeRange {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gt: Option<ByteSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gte: Option<ByteSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lt: Option<ByteSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lte: Option<ByteSize>,
}

impl ReleaseConstraints {
    pub fn size_bounds(&self) -> Result<(Option<u64>, Option<u64>), SearchError> {
        let mut min = self.min_size_bytes;
        let mut max = self.max_size_bytes;
        let invalid = || {
            SearchError::InvalidRequest(
                "Size conditions have an empty range or exceed integer byte limits".into(),
            )
        };
        if let Some(range) = &self.size {
            if range.gt.is_none()
                && range.gte.is_none()
                && range.lt.is_none()
                && range.lte.is_none()
            {
                return Err(invalid());
            }
            for (value, strict) in [(&range.gt, true), (&range.gte, false)] {
                if let Some(value) = value {
                    let (value, fractional) = value.integer_boundary()?;
                    let value = if strict || fractional {
                        value.checked_add(1).ok_or_else(invalid)?
                    } else {
                        value
                    };
                    min = Some(min.map_or(value, |old| old.max(value)));
                }
            }
            for (value, strict) in [(&range.lt, true), (&range.lte, false)] {
                if let Some(value) = value {
                    let (value, fractional) = value.integer_boundary()?;
                    let value = if strict && !fractional {
                        value.checked_sub(1).ok_or_else(invalid)?
                    } else {
                        value
                    };
                    max = Some(max.map_or(value, |old| old.min(value)));
                }
            }
        }
        if min.zip(max).is_some_and(|(min, max)| min > max) {
            return Err(invalid());
        }
        Ok((min, max))
    }
}

pub fn validate_filters(filters: &ReleaseConstraints) -> Result<(), SearchError> {
    // Reuse the native constraint validator, including canonical codecs/languages.
    AnalysisRequest {
        target: SearchTarget {
            title: "Torrentio identity".into(),
            ..Default::default()
        },
        constraints: filters.clone(),
        ..Default::default()
    }
    .validate()
}

pub(super) fn deserialize_resolutions<'de, D>(deserializer: D) -> Result<Vec<u16>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Height {
        Number(u16),
        Text(String),
    }
    Vec::<Height>::deserialize(deserializer)?
        .into_iter()
        .map(|value| match value {
            Height::Number(height) => Ok(height),
            Height::Text(text) => {
                let text = text.trim();
                text.strip_suffix(['p', 'P']).unwrap_or(text).parse().map_err(|_| {
                    serde::de::Error::custom("resolutions accepts heights such as 1080 or 1080p")
                })
            }
        })
        .collect()
}

/// A sole compound format declares both a remux and a Blu-ray source.
/// Lists of alternatives still require the regular structured fields.
pub(crate) fn expand_bluray_remux(arguments: &mut Value) -> Result<(), &'static str> {
    let Some(analysis) = arguments.get_mut("analysis").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    for key in ["constraints", "filters"] {
        let Some(fields) = analysis.get_mut(key).and_then(Value::as_object_mut) else {
            continue;
        };
        let Some([format]) = fields.get("formats").and_then(Value::as_array).map(Vec::as_slice) else {
            continue;
        };
        if !format.as_str().is_some_and(|value| matches!(
            value.trim().to_ascii_lowercase().as_str(), "blu-ray remux" | "bluray remux" | "blu ray remux"
        )) {
            continue;
        }
        if let Some(sources) = fields.get("release_sources") {
            let Some(sources) = sources.as_array() else {
                return Err("release_sources must be an array");
            };
            if sources.len() > 4 || !sources.iter().all(|source| {
                matches!(source.as_str(), Some("bluray" | "web" | "hdtv" | "dvd"))
            }) {
                return Err("release_sources accepts bluray, web, hdtv, dvd");
            }
            if !sources.is_empty() && !sources.iter().any(|source| source == "bluray") {
                return Err("Blu-ray Remux conflicts with the specified release_sources");
            }
        }
        fields.insert("formats".into(), json!(["remux"]));
        fields.insert("release_sources".into(), json!(["bluray"]));
    }
    Ok(())
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct FilterSummary {
    pub input: usize,
    pub matched: usize,
    pub uncertain: usize,
    pub excluded: usize,
    pub returned: usize,
}

impl FilterSummary {
    pub fn observe(&mut self, eligibility: Eligibility) {
        self.input += 1;
        match eligibility {
            Eligibility::Eligible => self.matched += 1,
            Eligibility::Uncertain => self.uncertain += 1,
            Eligibility::Excluded => self.excluded += 1,
        }
    }
}

pub(crate) fn eligibility(evaluations: &[CriterionEvaluation]) -> Eligibility {
    if evaluations
        .iter()
        .any(|v| v.state == CriterionState::Mismatch)
    {
        Eligibility::Excluded
    } else if evaluations
        .iter()
        .any(|v| v.state == CriterionState::Unknown)
    {
        Eligibility::Uncertain
    } else {
        Eligibility::Eligible
    }
}

/// Torrentio has already selected a work by catalog identity. Match release
/// metadata only, using the very same extractor and predicates as native search.
pub fn evaluate_release(
    result: &SearchResult,
    filters: &ReleaseConstraints,
) -> (Eligibility, Vec<CriterionEvaluation>, ReleaseAnalysis) {
    let (analysis, _) = super::extraction::extract_release(result, None);
    let criteria = super::matching::evaluate_constraints(result, &analysis, filters);
    (eligibility(&criteria), criteria, analysis)
}

/// MCP uses this one schema for native analysis.filters and torrentio_streams.
pub fn schema() -> Value {
    let size = json!({"oneOf":[{"type":"integer","minimum":0},{"type":"string"}],"description":"Integer bytes or e.g. 20 GB (decimal), 20 GiB (binary). Up to six fractional digits; bounds compare fractional thresholds exactly."});
    let formats = json!({"type":"array","items":{"type":"string","enum":SOURCE_FORMATS}});
    json!({"type":"object","additionalProperties":false,"description":"Strict AND filter: returns only results meeting every condition. Unknown/ambiguous facts do not pass. Values within one array are OR. All facts are source/title claims until inspected.","properties":{
        "formats":formats,"reject_formats":formats,"release_sources":{"type":"array","items":{"type":"string","enum":["bluray","web","hdtv","dvd"]},"description":"Source medium independently of Remux/encode; bluray also accepts explicitly Blu-ray Remux releases."},
        "size":{"type":"object","additionalProperties":false,"minProperties":1,"properties":{"gt":size,"gte":size,"lt":size,"lte":size},"description":"Native searches: total torrent size. Torrentio: reported stream file size. Example {\"gt\":\"20 GB\",\"lte\":\"80 GiB\"}."},
        "min_size_bytes":{"type":"integer","minimum":0},"max_size_bytes":{"type":"integer","minimum":0},"min_seeders":{"type":"integer","minimum":0},
        "resolutions":{"type":"array","items":{"type":"integer","enum":[480,576,720,1080,1440,2160,4320]}},"codecs":{"type":"array","items":{"type":"string","enum":["h264","hevc","av1","vp9","mpeg2","xvid"]}},
        "audio_languages":{"type":"array","items":{"type":"string","enum":AUDIO_LANGUAGES}},"subtitle_languages":{"type":"array","items":{"type":"string","enum":AUDIO_LANGUAGES}},"coverage":{"type":"string","enum":["single_episode","episode_batch","season_pack","multi_season_pack","complete_claim"]}
    }})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_search_aliases_deserialize_to_canonical_evidence_without_widening_filters() {
        let mut args = json!({"analysis":{
            "target":{"title":"Example","season":2,"episodes":[1]},
            "filters":{"resolutions":["1080p"],"formats":["Blu-ray Remux"]}
        }});
        expand_bluray_remux(&mut args).unwrap();
        let analysis: AnalysisRequest = serde_json::from_value(args["analysis"].clone()).unwrap();
        analysis.validate().unwrap();
        let episode = analysis.target.episodes.unwrap();
        assert_eq!((episode.start, episode.end), (1, 1));
        let filter = analysis.filters.unwrap();
        assert_eq!(filter.resolutions, [1080]);
        assert_eq!(filter.formats, ["remux"]);
        assert_eq!(filter.release_sources, ["bluray"]);
        args["analysis"]["filters"] = json!({"formats":["Blu-ray Remux"],"release_sources":["web"]});
        assert!(expand_bluray_remux(&mut args).is_err());
        args["analysis"]["filters"] = json!({"formats":["Blu-ray Remux","webdl"]});
        expand_bluray_remux(&mut args).unwrap();
        assert_eq!(args["analysis"]["filters"]["formats"], json!(["Blu-ray Remux","webdl"]));
    }
}
