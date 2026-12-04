//! Search external subtitle catalogs with an explicit work and optional file identity.
pub(super) mod providers;

use super::{status, torrentio_registry};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
    sync::LazyLock,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const OPERATION: &str = "subtitle_search";
const OPEN_SUBTITLES_BLOCK: usize = 64 * 1024;
const PROVIDERS: [&str; 4] = ["subdl", "subsource", "subscene", "stremio_opensubtitles"];
type SearchError = (&'static str, &'static str);
type Result<T> = std::result::Result<T, SearchError>;

fn invalid(message: &'static str) -> SearchError {
    ("ValueError", message)
}

pub(super) async fn search(
    arguments: Value,
    profile: Option<&Path>,
    cancel: CancellationToken,
) -> Value {
    let work = async {
        let request = Request::parse(&arguments)?;
        let profile = profile
            .map(Path::to_path_buf)
            .or_else(status::config_directory);
        let identity = request.identity(profile.as_deref()).await?;
        let config = providers::configuration(profile.as_deref()).await;
        let results = futures_util::future::join_all(
            request
                .providers
                .iter()
                .map(|provider| providers::find(provider, &config, &request, &identity)),
        )
        .await;
        let sources = request
            .providers
            .iter()
            .copied()
            .zip(results)
            .map(|(provider, result)| (provider.to_owned(), result))
            .collect();
        Ok::<_, SearchError>(request.report(identity, sources))
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => json!({"state":"cancelled"}),
        result = tokio::time::timeout(Duration::from_secs(120), work) => match result {
            Ok(Ok(report)) => report,
            Ok(Err((code, message))) => json!({"schema_version":1,"operation":OPERATION,
                "state":"failed","error":{"code":code,"message":message}}),
            Err(_) => json!({"schema_version":1,"state":"executor_timeout","side_effects_unknown":false}),
        }
    }
}

struct Request<'a> {
    query: &'a str,
    imdb: Option<&'a str>,
    language: &'a str,
    release_type: Option<&'a str>,
    episode: Option<(u64, u64)>,
    video_path: Option<&'a Path>,
    stream: Option<&'a str>,
    claimed_identity: Option<&'a Map<String, Value>>,
    providers: Vec<&'a str>,
}

impl<'a> Request<'a> {
    fn parse(args: &'a Value) -> Result<Self> {
        let keys = [
            "query",
            "imdb_id",
            "language",
            "release_type",
            "season",
            "episode",
            "stream_id",
            "video_path",
            "video_identity",
            "providers",
            "schema_version",
            "operation",
        ];
        if !args.as_object().is_some_and(|obj| {
            obj.contains_key("query") && obj.keys().all(|key| keys.contains(&key.as_str()))
        }) {
            return Err(invalid("Missing or unknown operation fields"));
        }
        let query = args["query"]
            .as_str()
            .filter(|query| !query.trim().is_empty())
            .ok_or(invalid("query must be a nonempty string"))?;
        let language = match args.get("language") {
            None => "ar",
            Some(value) => value
                .as_str()
                .filter(|s| (2..=3).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_lowercase()))
                .ok_or(invalid("language must be an explicit ISO language code"))?,
        };
        let imdb = if args["imdb_id"].is_null() {
            None
        } else {
            Some(
                args["imdb_id"]
                    .as_str()
                    .filter(|s| {
                        s.strip_prefix("tt").is_some_and(|digits| {
                            !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit())
                        })
                    })
                    .ok_or(invalid("Invalid imdb_id"))?,
            )
        };
        let release_type = if args["release_type"].is_null() {
            None
        } else {
            Some(
                args["release_type"]
                    .as_str()
                    .ok_or(invalid("Invalid release_type"))?,
            )
        };
        let episode = match (args.get("season"), args.get("episode")) {
            (None, None) => None,
            (Some(season), Some(episode)) => match (season.as_u64(), episode.as_u64()) {
                (Some(s @ 0..=10000), Some(e @ 1..=100000)) => Some((s, e)),
                _ => return Err(invalid("Invalid season/episode")),
            },
            _ => {
                return Err(invalid(
                    "Supply both season and episode for an exact episode lookup",
                ));
            }
        };
        if ["stream_id", "video_path", "video_identity"]
            .iter()
            .filter(|key| args.get(**key).is_some())
            .count()
            > 1
        {
            return Err(invalid(
                "Choose one video identity source: stream_id, video_path or video_identity",
            ));
        }
        let stream = args
            .get("stream_id")
            .map(|value| {
                value
                    .as_str()
                    .filter(|token| {
                        token.len() == 32
                            && token
                                .bytes()
                                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                    })
                    .ok_or(invalid("Invalid stream_id"))
            })
            .transpose()?;
        let video_path = args
            .get("video_path")
            .map(|value| {
                value
                    .as_str()
                    .map(Path::new)
                    .ok_or(invalid("video_path must name an existing local video"))
            })
            .transpose()?;
        let claimed_identity = args
            .get("video_identity")
            .map(validate_identity)
            .transpose()?;
        let mut providers = Vec::new();
        if let Some(values) = args.get("providers") {
            let error = invalid("Choose explicit subtitle provider IDs");
            for value in values.as_array().filter(|v| !v.is_empty()).ok_or(error)? {
                let provider = value
                    .as_str()
                    .filter(|p| PROVIDERS.contains(p))
                    .ok_or(error)?;
                if !providers.contains(&provider) {
                    providers.push(provider);
                }
            }
        } else {
            providers.extend(PROVIDERS);
        }
        Ok(Self {
            query,
            imdb,
            language,
            release_type,
            episode,
            video_path,
            stream,
            claimed_identity,
            providers,
        })
    }

    async fn identity(&self, profile: Option<&Path>) -> Result<Value> {
        if let Some(path) = self.video_path {
            let path = path.to_owned();
            return tokio::task::spawn_blocking(move || local_video_identity(&path))
                .await
                .map_err(|_| ("OSError", "OSError"))?;
        }
        if let Some(token) = self.stream {
            let directory = profile.ok_or(("OSError", "OSError"))?;
            let (_, stream) = torrentio_registry::load_stream(directory, token).await?;
            if let Some(identifier) = stream
                .get("catalog_id")
                .and_then(Value::as_str)
                .filter(|id| id.starts_with("tt"))
            {
                let work = self
                    .imdb
                    .unwrap_or_else(|| identifier.split(':').next().unwrap_or(identifier));
                let expected = match self.episode {
                    Some((season, episode)) => format!("{work}:{season}:{episode}"),
                    None => work.to_owned(),
                };
                if expected != identifier {
                    return Err(invalid(
                        "Subtitle work/episode identity differs from the selected Torrentio stream",
                    ));
                }
            }
            return Ok(stream
                .get("video_identity")
                .cloned()
                .unwrap_or_else(|| json!({"evidence_source":"torrentio_claims"})));
        }
        let mut identity = self.claimed_identity.cloned().unwrap_or_default();
        identity.insert("evidence_source".into(), json!("caller_claims"));
        Ok(Value::Object(identity))
    }

    fn report(&self, identity: Value, sources: Map<String, Value>) -> Value {
        let language = language_code(self.language);
        let mut candidates = Vec::new();
        for source in sources.values() {
            for item in source["subtitles"].as_array().into_iter().flatten() {
                if language_code(item["language"].as_str().unwrap_or_default()) != language {
                    continue;
                }
                let Some(mut candidate) = item.as_object().cloned() else {
                    continue;
                };
                candidate.remove("score");
                let source_claim = release_source_claim(&item["name"], &item["all_releases"]);
                let evidence = candidate.entry("match_evidence").or_insert_with(||
                    json!({"hash_match":"unknown","identity_source":identity["evidence_source"]}));
                evidence["release_type_claim"] = json!(source_claim);
                let platforms = platform_claims(&item["name"], &item["all_releases"]);
                if !platforms.is_empty() {
                    evidence["release_platform_claims"] = json!(platforms);
                }
                candidate.insert("deduced_type".into(), json!(source_claim));
                candidate.insert("timing_status".into(), json!("unknown"));
                candidates.push(candidate);
            }
        }
        let completed = sources
            .values()
            .filter(|source| source["success"] == true)
            .count();
        let state = if completed == sources.len() && completed > 0 {
            "completed"
        } else if completed > 0 {
            "partial"
        } else {
            "failed"
        };
        json!({"schema_version":1,"operation":OPERATION,"state":state,"query":self.query,
            "imdb_id":self.imdb,"season":self.episode.map(|e| e.0),"episode":self.episode.map(|e| e.1),
            "language":self.language,"release_type":self.release_type,"video_identity":identity,"sources":sources,
            "subtitles":candidates,"ranked_subtitles":candidates,"ordering":"provider_order_not_quality_or_sync_rank"})
    }
}

fn validate_identity(value: &Value) -> Result<&Map<String, Value>> {
    let object = value
        .as_object()
        .filter(|obj| {
            obj.keys().all(|k| {
                [
                    "filename",
                    "size_bytes",
                    "opensubtitles_hash",
                    "evidence_source",
                ]
                .contains(&k.as_str())
            })
        })
        .ok_or(invalid("Invalid video_identity"))?;
    if object.get("filename").is_some_and(|v| {
        !v.as_str().is_some_and(|s| {
            !s.is_empty() && s.chars().count() <= 4096 && !s.bytes().any(|c| c < 32)
        })
    }) {
        return Err(invalid("Invalid video filename"));
    }
    if object
        .get("size_bytes")
        .is_some_and(|v| !v.as_u64().is_some_and(|n| n > 0))
    {
        return Err(invalid("Invalid video size_bytes"));
    }
    if object.get("opensubtitles_hash").is_some_and(|v| {
        !v.as_str()
            .is_some_and(|s| s.len() == 16 && s.bytes().all(|c| c.is_ascii_hexdigit()))
    }) {
        return Err(invalid(
            "OpenSubtitles hash must be 16 hexadecimal characters; never use a torrent infohash",
        ));
    }
    Ok(object)
}

fn local_video_identity(path: &Path) -> Result<Value> {
    if !path.is_file() {
        return Err(invalid("video_path must name an existing local video"));
    }
    let os_error = |_| ("OSError", "OSError");
    let mut file = std::fs::File::open(path).map_err(os_error)?;
    let size = file.seek(SeekFrom::End(0)).map_err(os_error)?;
    let mut identity = json!({"filename":path.file_name().unwrap_or_default().to_string_lossy(),
        "size_bytes":size,"evidence_source":"local_file"});
    if size >= (2 * OPEN_SUBTITLES_BLOCK) as u64 {
        let changed = invalid("Video changed while computing its subtitle identity");
        let mut block = vec![0u8; OPEN_SUBTITLES_BLOCK];
        let mut hash = size;
        for offset in [0, size - OPEN_SUBTITLES_BLOCK as u64] {
            file.seek(SeekFrom::Start(offset)).map_err(os_error)?;
            file.read_exact(&mut block).map_err(|err| {
                if err.kind() == std::io::ErrorKind::UnexpectedEof {
                    changed
                } else {
                    os_error(err)
                }
            })?;
            for word in block.chunks_exact(8) {
                hash = hash.wrapping_add(u64::from_le_bytes(word.try_into().unwrap()));
            }
        }
        if file.seek(SeekFrom::End(0)).map_err(os_error)? != size {
            return Err(changed);
        }
        identity["opensubtitles_hash"] = json!(format!("{hash:016x}"));
    }
    Ok(identity)
}

fn language_code(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    match value.as_str() {
        "ar" | "arabic" => "ara",
        "en" | "english" => "eng",
        "ja" | "japanese" => "jpn",
        "fr" | "fra" => "fre",
        "es" => "spa",
        "de" | "deu" => "ger",
        "zh" | "zho" => "chi",
        "ko" => "kor",
        "ru" => "rus",
        "fa" | "fas" => "per",
        "pt" => "por",
        "tr" => "tur",
        "it" => "ita",
        "nl" | "nld" => "dut",
        "sv" => "swe",
        "da" => "dan",
        "no" => "nor",
        "fi" => "fin",
        "pl" => "pol",
        "uk" => "ukr",
        "cs" | "ces" => "cze",
        "ro" | "ron" => "rum",
        "id" => "ind",
        "ms" | "msa" => "may",
        "th" => "tha",
        "vi" => "vie",
        "hi" => "hin",
        "he" => "heb",
        "bn" => "ben",
        "ta" => "tam",
        "te" => "tel",
        _ => return value,
    }
    .into()
}

fn release_names<'a>(name: &'a Value, releases: &'a Value) -> impl Iterator<Item = &'a str> {
    let releases = match releases {
        Value::Null => &[][..],
        Value::Array(items) => items.as_slice(),
        other => std::slice::from_ref(other),
    };
    name.as_str().into_iter().chain(releases.iter().filter_map(Value::as_str))
}

fn release_source_claim(name: &Value, releases: &Value) -> &'static str {
    static SIGNALS: LazyLock<[(&str, Regex); 3]> = LazyLock::new(|| {
        [
            (
                "bluray",
                Regex::new(r"(?i)(?:^|[^a-z0-9])(?:blu[ ._-]?ray|b[dr]rip)(?:$|[^a-z0-9])")
                    .unwrap(),
            ),
            (
                "web",
                Regex::new(r"(?i)(?:^|[^a-z0-9])web(?:[ ._-]?(?:dl|rip))?(?:$|[^a-z0-9])").unwrap(),
            ),
            (
                "dvd",
                Regex::new(r"(?i)(?:^|[^a-z0-9])dvd(?:rip)?(?:$|[^a-z0-9])").unwrap(),
            ),
        ]
    });
    SIGNALS
        .iter()
        .find(|(_, regex)| release_names(name, releases).any(|label| regex.is_match(label)))
        .map(|(claim, _)| *claim)
        .unwrap_or("unknown")
}

fn platform_claims(name: &Value, releases: &Value) -> Vec<&'static str> {
    // Keep this tied to WEB release notation. A film title containing
    // "Shahid" or an uploader name containing "Amazon" is not evidence.
    const LABELS: &[(&str, &str)] = &[
        ("netflix", "nf|netflix"), ("prime_video", "amzn|prime[ ._-]+video"),
        ("apple_tv", "atvp|itun|apple[ ._-]+tv"), ("disney_plus", "dsnp|dsny"),
        ("hulu", "hulu"), ("peacock", "pcok|peacock"), ("shahid", "shahid"),
        ("osn", "osn"),
    ];
    static PATTERNS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
        LABELS.iter().map(|&(platform, codes)| {
            let web = "web[ ._-]*(?:dl|rip)";
            let code = format!("(?:{codes})");
            let pattern = format!(r"(?i)(?:^|[^a-z0-9])(?:{code}[ ._-]+{web}|{web}[ ._-]+{code})(?:$|[^a-z0-9])");
            (platform, Regex::new(&pattern).expect("fixed subtitle release platform pattern"))
        }).collect()
    });
    PATTERNS.iter().filter_map(|(platform, pattern)| {
        release_names(name, releases).any(|label| pattern.is_match(label)).then_some(*platform)
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_identity_only_hashes_both_64_kib_ends() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("حلقة.mkv");
        let first = 3u64.to_le_bytes().repeat(8192);
        let last = 7u64.to_le_bytes().repeat(8192);
        let bytes = [first.as_slice(), b"middle is not hashed", last.as_slice()].concat();
        std::fs::write(&file, &bytes).unwrap();
        let identity = local_video_identity(&file).unwrap();
        assert_eq!(
            identity,
            json!({"filename":"حلقة.mkv","size_bytes":bytes.len(),"evidence_source":"local_file",
            "opensubtitles_hash":format!("{:016x}", bytes.len() + 8192 * (3 + 7))})
        );
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
    }

    #[tokio::test]
    async fn rejects_wrong_stream_episode_before_any_provider_requests() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("torrentx-streams");
        std::fs::create_dir(&store).unwrap();
        let token = "ab".repeat(16);
        let record = json!({"expires_at":4_000_000_000u64,"url":"https://torrentio.strem.fun/resolve/torbox/private-fixture-key",
            "stream":{"stream_id":token,"transport":"debrid","catalog_id":"tt123:1:2","video_identity":{
                "filename":"file.mkv","size_bytes":1234,"evidence_source":"torrentio_claims"}}});
        std::fs::write(store.join(format!("{token}.json")), record.to_string()).unwrap();
        let request = json!({"query":"chosen","imdb_id":"tt123","season":1,"episode":3,"stream_id":token,
            "providers":["stremio_opensubtitles"]});
        let error = search(request, Some(dir.path()), CancellationToken::new()).await;
        assert_eq!(
            error["error"]["message"],
            "Subtitle work/episode identity differs from the selected Torrentio stream"
        );
        let correct = json!({"query":"chosen","season":1,"episode":2,"stream_id":token,"providers":["subscene","subdl"]});
        let result = search(correct, Some(dir.path()), CancellationToken::new()).await;
        assert_eq!(result["video_identity"], record["stream"]["video_identity"]);
        assert_eq!(result["state"], "failed");
        assert!(!result.to_string().contains("private-fixture-key"));
    }

    #[test]
    fn report_keeps_provider_order_and_has_no_timing_inference() {
        let input = json!({"query":"chosen","providers":["subscene","subdl"]});
        let request = Request::parse(&input).unwrap();
        let sources = [
            (
                "subscene".to_owned(),
                json!({"success":true,"subtitles":[
                {"id":"1","language":"Arabic","name":"Film.Retail.BluRay","score":999},
                {"id":"2","language":"eng","name":"film"}]}),
            ),
            (
                "subdl".to_owned(),
                json!({"success":true,"subtitles":[
                {"id":"3","language":"ar","name":"Shahid","all_releases":["WEB-DL", "FGT"]},
                {"id":"4","language":"ar","name":"Film.1080p.NF.WEB-DL",
                    "all_releases":["Film.1080p.WEB-DL.OSN"]}]}),
            ),
        ]
        .into_iter()
        .collect();
        let result = request.report(json!({"evidence_source":"caller_claims"}), sources);
        let rows = result["subtitles"].as_array().unwrap();
        assert_eq!(
            rows.iter()
                .map(|x| x["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["1", "3", "4"]
        );
        assert_eq!(
            rows.iter()
                .map(|x| x["deduced_type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["bluray", "web", "web"]
        );
        assert!(rows[1]["match_evidence"].get("release_platform_claims").is_none());
        assert_eq!(rows[2]["match_evidence"]["release_platform_claims"], json!(["netflix", "osn"]));
        assert!(
            rows.iter()
                .all(|x| x["timing_status"] == "unknown" && x.get("score").is_none())
        );
        assert_eq!(result["subtitles"], result["ranked_subtitles"]);
    }
}
