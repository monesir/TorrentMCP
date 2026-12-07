//! The MCP server against an in-memory client, and the `torrentx mcp` binary.
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as AsyncBufReader, Lines};
use tokio_util::sync::CancellationToken;
use torrent_search::{
    SearchError, SearchLimits, SearchRequest, SearchResult, SearchSource, SourceDescriptor,
    SourceObservation, SourceOutcome, SourceReport, SourceStatus, TorrentReference,
    mcp::{McpConfig, serve},
    torrent::TorrentRuntime,
};

struct Source(SourceDescriptor, Duration);

fn result(title: &str, id: u64, seeders: u64) -> SearchResult {
    let hash = format!("{id:040x}");
    SearchResult {
        title: title.into(),
        reference: TorrentReference::Magnet {
            uri: format!("magnet:?xt=urn:btih:{hash}"),
            info_hash_v1: Some(hash),
        },
        observations: vec![SourceObservation {
            source_id: "fixture".into(),
            title: title.into(),
            raw_title: None,
            site_url: "https://example.org".into(),
            description_url: None,
            size_bytes: Some(4 << 30),
            seeders: Some(seeders),
            leechers: None,
            published_unix: None,
            observed_at_unix: 1,
        }],
    }
}

#[async_trait]
impl SearchSource for Source {
    fn descriptor(&self) -> &SourceDescriptor {
        &self.0
    }
    async fn search(
        &self,
        _: &SearchRequest,
        _: &SearchLimits,
        _: CancellationToken,
    ) -> SourceOutcome {
        if !self.1.is_zero() {
            tokio::time::sleep(self.1).await;
        }
        let results: Vec<_> = (0..30)
            .map(|i| {
                result(
                    &format!("Shogun S01E{:02} 1080p WEB-DL x265", i + 1),
                    i + 1,
                    50 + i,
                )
            })
            .chain([result("Shogun S01 720p HDTV", 99, 500)])
            .collect();
        SourceOutcome {
            report: SourceReport {
                source_id: "fixture".into(),
                status: SourceStatus::Completed,
                elapsed_ms: 1,
                result_count: results.len(),
                limited: false,
                error: None,
                queried_category: None,
                failure_kind: None,
                search_route: None,
            },
            results,
        }
    }
    async fn resolve(
        &self,
        _: &str,
        _: &SearchLimits,
        _: CancellationToken,
    ) -> Result<TorrentReference, SearchError> {
        unreachable!()
    }
}

struct Client {
    to_server: tokio::io::DuplexStream,
    from_server: Lines<AsyncBufReader<tokio::io::DuplexStream>>,
    server: tokio::task::JoinHandle<Result<(), SearchError>>,
    _cache: tempfile::TempDir,
}

impl Client {
    fn start() -> Self {
        Self::start_with_source_delay(Duration::ZERO)
    }

    fn start_with_source_delay(delay: Duration) -> Self {
        let cache = tempfile::tempdir().unwrap();
        let config = McpConfig {
            sources: vec![Arc::new(Source(SourceDescriptor {
                id: "fixture".into(),
                name: "fixture".into(),
                site_url: "https://example.org".into(),
                categories: vec!["all".into()],
                resolves_http: false,
                scope: Default::default(),
                language: None,
                alternate_of: None,
                retired: None,
            }, delay))],
            ffprobe: "missing-ffprobe".into(),
            runtime: TorrentRuntime {
                rqbit: "missing-rqbit".into(),
                cache_directory: cache.path().into(),
                download_limit_bytes_per_second: None,
            },
            idle: Duration::from_secs(60),
            execution: torrent_search::execution::ExecutionBridge {
                python: std::env::var_os("TORRENT_SEARCH_TEST_PYTHON")
                    .map(Into::into)
                    .unwrap_or_else(|| "python".into()),
                skill_directory: Path::new(env!("CARGO_MANIFEST_DIR")).join("skills/torrentx"),
            },
        };
        let (to_server, server_in) = tokio::io::duplex(1 << 20);
        let (server_out, from_server) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(serve(config, AsyncBufReader::new(server_in), server_out));
        Self {
            to_server,
            from_server: AsyncBufReader::new(from_server).lines(),
            server,
            _cache: cache,
        }
    }

    async fn send(&mut self, message: Value) {
        let mut line = serde_json::to_vec(&message).unwrap();
        line.push(b'\n');
        self.to_server.write_all(&line).await.unwrap();
    }

    async fn receive(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(30), self.from_server.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        let reply = self.receive().await;
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }

    async fn call(&mut self, id: u64, tool: &str, arguments: Value) -> (bool, Value) {
        let reply = self
            .request(
                id,
                "tools/call",
                json!({"name": tool, "arguments": arguments}),
            )
            .await;
        let result = &reply["result"];
        let text = result["content"][0]["text"].as_str().unwrap();
        (
            result["isError"].as_bool().unwrap(),
            serde_json::from_str(text).unwrap_or_else(|_| json!(text)),
        )
    }

    async fn close(self) {
        drop(self.to_server);
        tokio::time::timeout(Duration::from_secs(30), self.server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn initializes_lists_tools_and_answers_protocol_errors() {
    let mut client = Client::start();
    let init = client
        .request(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "test", "version": "1"}}),
        )
        .await;
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "torrentx");
    assert!(
        init["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("nothing about that file's streams is known")
    );
    // Notifications get no reply; the next reply belongs to the next request.
    client
        .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await;
    let old = client
        .request(2, "initialize", json!({"protocolVersion": "1999-01-01"}))
        .await;
    assert_eq!(old["result"]["protocolVersion"], "2025-06-18");

    let tools = client.request(3, "tools/list", json!({})).await;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "find",
            "read_batch",
            "search",
            "torrent_files",
            "inspect_torrent",
            "inspect_media",
            "torrent_subtitle_download",
            "compare_subtitles",
            "subtitle_tracks",
            "subtitle_extract",
            "prepare_subtitles",
            "search_page",
            "search_start",
            "search_status",
            "search_cancel",
            "request_state",
            "subtitle_validate",
            "compare_subtitle_text",
            "audit_season",
            "media_identity",
            "music_release",
            "monitor_list",
            "monitor_check",
            "subtitle_folder_watch",
            "movie_radar",
            "provider_library",
            "torbox_cache",
            "torrentx_dashboard",
            "provider_files",
            "monitor_manage",
            "storage",
            "subtitle_deduplicate",
            "media_mux",
            "download_watch",
            "subtitle_repair_encoding",
            "subtitle_shift",
            "download",
            "play",
            "subtitle_search",
            "subtitle_download",
            "subtitle_sync",
            "execution_status",
            "torrentio_streams",
            "inspect_stream",
            "compare_stream_subtitles"
        ]
    );
    for tool in tools["result"]["tools"].as_array().unwrap() {
        assert_eq!(tool["inputSchema"]["type"], "object");
    }
    let download = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "download")
        .unwrap();
    let services =
        download["inputSchema"]["properties"]["download"]["properties"]["service"]["enum"]
            .as_array()
            .unwrap();
    let owners =
        download["inputSchema"]["properties"]["reference"]["properties"]["service"]["enum"]
            .as_array()
            .unwrap();
    for service in [
        "realdebrid",
        "alldebrid",
        "offcloud",
        "torbox",
        "premiumize",
        "debridlink",
        "easydebrid",
    ] {
        assert!(services.contains(&json!(service)));
        assert!(owners.contains(&json!(service)));
    }
    let torrentio = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "torrentio_streams")
        .unwrap();
    assert_eq!(
        torrentio["inputSchema"]["properties"]["filters"]["properties"]["cached_only"]["type"],
        "boolean"
    );
    assert!(torrentio["inputSchema"]["properties"]["filters"]["properties"]["services"]["items"]["enum"].as_array().unwrap().contains(&json!("torbox")));

    assert_eq!(
        client.request(4, "ping", json!({})).await["result"],
        json!({})
    );
    assert_eq!(
        client.request(5, "unsupported/method", json!({})).await["error"]["code"],
        -32601
    );
    assert_eq!(
        client
            .request(6, "tools/call", json!({"name": "nope", "arguments": {}}))
            .await["error"]["code"],
        -32602
    );
    client.to_server.write_all(b"{not json\n").await.unwrap();
    assert_eq!(client.receive().await["error"]["code"], -32700);
    client.close().await;
}

#[tokio::test]
async fn search_is_compact_by_default_and_full_on_request() {
    let mut client = Client::start();
    let arguments = json!({
        "search": {"query": "shogun"},
        "analysis": {"target": {"title": "Shogun", "season": 1},
                     "constraints": {"resolutions": [1080]}}
    });
    let (is_error, compact) = client.call(1, "search", arguments.clone()).await;
    assert!(!is_error);
    assert_eq!(compact["status"], "completed");
    let result = &compact["result"];
    assert_eq!(result["results_total"], 31);
    assert_eq!(result["results_shown"], 20);
    assert_eq!(result["summary"]["excluded"], 1);
    let first = &result["results"][0];
    assert_eq!(first["eligibility"], "eligible");
    assert_eq!(first["claimed"]["resolution"], 1080);
    assert_eq!(first["claimed"]["video_codec"], "hevc");
    assert!(
        first["reference"]["uri"]
            .as_str()
            .unwrap()
            .starts_with("magnet:")
    );
    let hdtv = result["results"]
        .as_array()
        .unwrap()
        .iter()
        .chain([&Value::Null])
        .find(|r| r["title"] == "Shogun S01 720p HDTV");
    // Excluded results rank last, past the first 20.
    assert!(hdtv.is_none());

    let mut more = arguments.clone();
    more["max_results"] = json!(40);
    let (_, all) = client.call(2, "search", more).await;
    let excluded = all["result"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["title"] == "Shogun S01 720p HDTV")
        .unwrap();
    assert_eq!(excluded["eligibility"], "excluded");
    assert!(
        excluded["problems"][0]
            .as_str()
            .unwrap()
            .starts_with("resolution: mismatch")
    );

    let mut full = arguments;
    full["view"] = json!("full");
    let (_, full) = client.call(3, "search", full).await;
    assert_eq!(full["result"]["results"].as_array().unwrap().len(), 31);
    assert!(full["result"]["results"][0]["analysis"]["titles"].is_array());
    client.close().await;
}

#[tokio::test]
async fn failures_are_tool_errors_with_their_reason() {
    let mut client = Client::start();
    let (is_error, response) = client
        .call(1, "search", json!({"search": {"query": "x"}}))
        .await;
    assert!(is_error, "missing analysis is an invalid request");
    assert_eq!(response["error"]["code"], "invalid_request");

    // A pasted magnet needs no info_hash_v1; without rqbit the read fails
    // and says why.
    let (is_error, response) = client
        .call(
            2,
            "inspect_torrent",
            json!({"reference": {"kind": "magnet",
                                 "uri": format!("magnet:?xt=urn:btih:{}", "b".repeat(40))}}),
        )
        .await;
    assert!(is_error);
    assert_ne!(response["error"]["code"], "invalid_request", "{response}");

    let (is_error, response) = client
        .call(
            3,
            "search",
            json!({"search": {"query": "x"}, "view": "tiny"}),
        )
        .await;
    assert!(is_error);
    assert!(response.as_str().unwrap().contains("view"));
    client.close().await;
}

#[tokio::test]
async fn strict_search_filters_run_before_compact_limits_and_report_actual_returned_count() {
    let mut client = Client::start();
    let (error,value)=client.call(1,"search",json!({"search":{"query":"Shogun"},"analysis":{"target":{"title":"Shogun"},"filters":{"formats":["webdl"],"size":{"gte":"4 GiB"},"min_seeders":75}},"max_results":1})).await;
    assert!(!error, "{value}");
    assert_eq!(value["result"]["results"].as_array().unwrap().len(), 1);
    assert_eq!(
        value["result"]["filter_summary"],
        json!({"input":31,"matched":5,"uncertain":0,"excluded":26,"returned":1})
    );
    assert_eq!(value["result"]["results_total"], 5);
    assert!(value["result"]["results"][0]["seeders"].as_u64().unwrap() >= 75);
    let (error,value)=client.call(2,"torrentio_streams",json!({"media_type":"movie","id":"tt123","filters":{"cached_only":true,"transports":["p2p"]}})).await;
    assert!(error);
    assert_eq!(value["error"]["code"], "invalid_request");
    client.close().await;
}

#[tokio::test]
async fn independent_execution_tools_validate_without_research_or_side_effects() {
    let mut client = Client::start();
    for (i, (name, arguments)) in [
        (
            "download",
            json!({"reference":{"kind":"torrentio_stream","id":"../bad"}}),
        ),
        (
            "play",
            json!({"media":"missing-file.mkv","stream_id":"a".repeat(32)}),
        ),
        (
            "subtitle_search",
            json!({"query":"chosen","language":["ar"]}),
        ),
        ("subtitle_download", json!({"subtitle":{},"output_dir":"."})),
        (
            "subtitle_sync",
            json!({"video_path":"missing.mkv","subtitle_path":"missing.srt"}),
        ),
        ("execution_status", json!({"job_id":"../bad"})),
        (
            "torrentio_streams",
            json!({"media_type":"series","id":"tt123"}),
        ),
        (
            "inspect_stream",
            json!({"stream_id":"a".repeat(32),"limits":{"timeout_seconds":0}}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let response = client
            .request(
                100 + i as u64,
                "tools/call",
                json!({"name":name,"arguments":arguments}),
            )
            .await;
        let result = &response["result"];
        assert_eq!(result["isError"], true, "{name}: {result}");
        assert_eq!(result["structuredContent"]["state"], "failed", "{result}");
        let text: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, result["structuredContent"]);
    }
    client.close().await;
}

#[test]
fn the_binary_speaks_mcp_on_stdio() {
    let directory = tempfile::tempdir().unwrap();
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources");
    let mut server = Command::new(env!("CARGO_BIN_EXE_torrentx"))
        .arg("--assets")
        .arg(assets)
        .args([
            "--python",
            "missing-python",
            "--rqbit",
            "missing-rqbit",
            "--ffprobe",
            "missing-ffprobe",
        ])
        .arg("--torrent-cache")
        .arg(directory.path().join("cache"))
        .arg("mcp")
        .current_dir(directory.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut exchange = |message: Value| -> Value {
        writeln!(input, "{message}").unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };
    let init = exchange(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-03-26", "capabilities": {},
                   "clientInfo": {"name": "t", "version": "1"}}}));
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    let listed = exchange(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 45);
    drop(input);
    let status = server.wait().unwrap();
    assert!(status.success(), "closing stdin stops the server cleanly");
}

#[tokio::test]
async fn dashboard_serves_one_resource_and_validates_display_inputs() {
    let mut client = Client::start();
    let init = client.request(1, "initialize", json!({"protocolVersion":"2025-11-25"})).await;
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    assert!(init["result"]["capabilities"]["resources"].is_object());
    let uri = "ui://torrentx/dashboard.html";
    let tools = client.request(8, "tools/list", json!({})).await;
    let dashboard = tools["result"]["tools"].as_array().unwrap().iter()
        .find(|tool| tool["name"] == "torrentx_dashboard").unwrap();
    // Antigravity renders a linked resource inline unless an entrypoint is declared.
    assert_eq!(dashboard["_meta"], json!({"ui":{"resourceUri":uri}}));
    assert_eq!(dashboard["inputSchema"]["properties"]["view"]["const"], "download");
    let listed = client.request(2, "resources/list", json!({})).await;
    assert_eq!(listed["result"]["resources"][0]["uri"], uri);
    let html = client.request(3, "resources/read", json!({"uri":uri})).await;
    assert_eq!(html["result"]["contents"][0]["mimeType"], "text/html;profile=mcp-app");
    assert!(html["result"]["contents"][0]["text"].as_str().unwrap().contains("ui/initialize"));
    let denied = client.request(4, "resources/read", json!({"uri":"file:///C:/config.json"})).await;
    assert_eq!(denied["error"]["code"], -32002);
    let submitted = client.request(5, "tools/call", json!({"name":"torrentx_dashboard",
        "arguments":{"report":{"operation":"download","state":"submitted"}}})).await;
    assert_eq!(submitted["result"]["isError"], false);
    assert_eq!(submitted["result"]["structuredContent"]["view"], "download");
    let live = client.request(6, "tools/call", json!({"name":"torrentx_dashboard",
        "arguments":{"job_id":"a".repeat(32)}})).await;
    assert_eq!(live["result"]["isError"], false);
    assert_eq!(live["result"]["structuredContent"]["job_id"], "a".repeat(32));
    for view in ["search", "releases", "files", "subtitles", "season"] {
        assert!(client.call(7, "torrentx_dashboard", json!({"view":view,"job_id":"a".repeat(32)})).await.0);
    }
    for args in [
        json!({}),
        json!({"job_id":"search-job"}),
        json!({"report":{"operation":"play","state":"submitted"}}),
        json!({"report":{"operation":"download","state":"submitted","padding":"x".repeat(200_000)}}),
        json!({"report":{"operation":"download","state":"submitted","job_id":"a".repeat(32)},"job_id":"b".repeat(32)}),
        json!({"job_id":"a".repeat(32),"action":"download"}),
    ] {
        assert!(client.call(7, "torrentx_dashboard", args).await.0);
    }
    client.close().await;
}

#[tokio::test]
async fn read_batch_matches_sequential_evidence_and_rejects_mutations() {
    let mut client = Client::start_with_source_delay(Duration::from_millis(100));
    let args = json!({"search":{"query":"Shogun","sources":["fixture"]},
        "analysis":{"target":{"title":"Shogun"},"filters":{"resolutions":[1080]}},
        "cache":{"service":"torbox","mode":"off"},"max_results":3});
    let mut wider = args.clone();
    wider["analysis"].as_object_mut().unwrap().remove("filters");
    let (rejected, _) = client.call(1, "read_batch", json!({"calls":[
        {"id":"safe","tool":"search","arguments":args},
        {"id":"mutation","tool":"download","arguments":{}}
    ]})).await;
    assert!(rejected);
    let (duplicate, _) = client.call(2, "read_batch", json!({"calls":[
        {"id":"same","tool":"search","arguments":args}, {"id":"same","tool":"search","arguments":args}
    ]})).await;
    assert!(duplicate);
    let (rejected, reason) = client.call(3, "read_batch", json!({"calls":[
        {"id":"stream","tool":"inspect_stream","arguments":{
            "stream_id":"a".repeat(32),"allow_provider_download":true
        }}
    ]})).await;
    assert!(rejected);
    assert!(reason.as_str().unwrap().contains("standalone inspect_stream"));
    let mut before = Vec::new();
    let mut after = Vec::new();
    let mut bytes = None;
    for round in 0..5 {
        let run = 10 + round * 10;
        let mut sequential = None;
        let mut batched = None;
        for batch in [round % 2 != 0, round % 2 == 0] {
            let start = std::time::Instant::now();
            if batch {
                let (failed, value) = client.call(run, "read_batch", json!({"calls":[
                    {"id":"strict","tool":"search","arguments":args},
                    {"id":"wider","tool":"search","arguments":wider},
                    {"id":"invalid","tool":"torrent_files","arguments":{}}
                ]})).await;
                assert!(!failed);
                after.push(start.elapsed().as_millis());
                batched = Some(value);
            } else {
                let first = client.call(run+1, "search", args.clone()).await;
                let second = client.call(run+2, "search", wider.clone()).await;
                let invalid = client.call(run+3, "torrent_files", json!({})).await;
                before.push(start.elapsed().as_millis());
                sequential = Some([first, second, invalid]);
            }
        }
        let batched = batched.unwrap();
        let sequential = sequential.unwrap();
        assert_eq!(batched["state"], "partial");
        for (i, id) in ["strict", "wider", "invalid"].iter().enumerate() {
            assert_eq!(batched["results"][i]["id"], *id);
            assert_eq!(batched["results"][i]["is_error"], sequential[i].0);
            let stable = |mut result: Value| {
                if let Some(fields) = result.as_object_mut() {
                    fields.remove("elapsed_ms");
                }
                result
            };
            assert_eq!(stable(batched["results"][i]["result"].clone()), stable(sequential[i].1.clone()));
        }
        bytes = Some((sequential.iter().map(|(_, result)| result.to_string().len()).sum::<usize>(),
                      batched.to_string().len()));
    }
    before.sort_unstable();
    after.sort_unstable();
    println!("sequential_calls=3 batch_calls=1 sequential_median_ms={} batch_median_ms={} text_json_bytes={bytes:?}",
             before[2], after[2]);
    client.close().await;
}

#[tokio::test]
async fn large_independent_batch_preserves_all_ten_evidence_records() {
    let mut client = Client::start_with_source_delay(Duration::from_millis(80));
    let calls: Vec<_> = (1..=10).map(|index| json!({
        "id":format!("variant-{index}"),"tool":"search",
        "arguments":{"search":{"query":format!("Shogun {index}"),"sources":["fixture"]},
            "analysis":{"target":{"title":"Shogun"},"filters":{"resolutions":[1080]}},
            "cache":{"service":"torbox","mode":"off"},"max_results":1}
    })).collect();
    let start = std::time::Instant::now();
    let mut baseline = Vec::new();
    for (index, call) in calls.iter().enumerate() {
        let (failed, mut result) = client.call(index as u64 + 1, "search", call["arguments"].clone()).await;
        assert!(!failed);
        result.as_object_mut().unwrap().remove("elapsed_ms");
        baseline.push(result);
    }
    let before_ms = start.elapsed().as_millis();
    let start = std::time::Instant::now();
    let (failed, batch) = client.call(11, "read_batch", json!({"calls":calls})).await;
    let after_ms = start.elapsed().as_millis();
    assert!(!failed);
    assert_eq!(batch["state"], "completed");
    for (index, item) in batch["results"].as_array().unwrap().iter().enumerate() {
        assert_eq!(item["id"], calls[index]["id"]);
        let mut result = item["result"].clone();
        result.as_object_mut().unwrap().remove("elapsed_ms");
        assert_eq!(result, baseline[index]);
    }
    assert_eq!(batch["results"].as_array().unwrap().len(), baseline.len());
    println!("large_batch_calls_before=10 large_batch_calls_after=1 large_batch_ms_before={before_ms} large_batch_ms_after={after_ms}");
    client.close().await;
}

#[tokio::test]
async fn progressive_status_can_wait_for_completion_without_repeated_requests() {
    let mut client = Client::start_with_source_delay(Duration::from_millis(250));
    let args = json!({"search":{"query":"Shogun","sources":["fixture"]},
        "analysis":{"target":{"title":"Shogun"}},"cache":{"service":"torbox","mode":"off"}});
    let (_, baseline) = client.call(1, "search_start", args.clone()).await;
    let start = std::time::Instant::now();
    let (mut polls, mut bytes) = (0, 0);
    let baseline_done = loop {
        let (_, status) = client.call(10 + polls, "search_status",
                                      json!({"job_id":baseline["job_id"]})).await;
        polls += 1;
        bytes += status.to_string().len();
        if status["done"] == true {
            break status;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let baseline_ms = start.elapsed().as_millis();
    let (_, first) = client.call(2, "search_start", args).await;
    let id = &first["job_id"];
    let (invalid, _) = client.call(3, "search_status", json!({"job_id":id,"wait_ms":20001})).await;
    assert!(invalid);
    let (_, early) = client.call(4, "search_status", json!({"job_id":id,"wait_ms":1})).await;
    assert_eq!(early["done"], false);
    let start = std::time::Instant::now();
    let (_, final_result) = client.call(5, "search_status", json!({"job_id":id,"wait_ms":2000})).await;
    let wait_ms = start.elapsed().as_millis();
    assert_eq!(final_result["done"], true);
    assert_eq!(baseline_done["result"], final_result["result"]);
    assert!(polls > 1);
    println!("poll_calls={polls} wait_calls=1 poll_ms={baseline_ms} wait_ms={wait_ms} poll_text_bytes={bytes} wait_text_bytes={}",
             final_result.to_string().len());
    let (_, repeated) = client.call(6, "search_status", json!({"job_id":id})).await;
    assert_eq!(final_result, repeated);
    client.close().await;
}

#[tokio::test]
async fn search_start_can_replace_the_polling_round_trip() {
    let mut client = Client::start_with_source_delay(Duration::from_millis(650));
    let mut args = json!({"search":{"query":"Shogun","sources":["fixture"]},
        "analysis":{"target":{"title":"Shogun"},"filters":{"resolutions":[1080]}},
        "cache":{"service":"torbox","mode":"off"},"max_results":3});
    let start = std::time::Instant::now();
    let (_, mut prior) = client.call(1, "search_start", args.clone()).await;
    let mut calls = 1;
    let mut bytes = prior.to_string().len();
    while prior["done"] == false && calls < 30 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        calls += 1;
        (_, prior) = client.call(calls, "search_status", json!({"job_id":prior["job_id"]})).await;
        bytes += prior.to_string().len();
    }
    let prior_ms = start.elapsed().as_millis();
    assert_eq!(prior["done"], true);
    args["wait_ms"] = json!(2000);
    let start = std::time::Instant::now();
    let (failed, final_result) = client.call(100, "search_start", args.clone()).await;
    assert!(!failed);
    assert_eq!(final_result["done"], true);
    assert_eq!(prior["result"], final_result["result"]);
    println!("start_poll_calls={calls} start_wait_calls=1 start_poll_ms={prior_ms} start_wait_ms={} start_poll_bytes={bytes} start_wait_bytes={}",
             start.elapsed().as_millis(), final_result.to_string().len());
    args["wait_ms"] = json!(1);
    let (_, partial) = client.call(101, "search_start", args).await;
    assert_eq!(partial["done"], false);
    assert!(partial["job_id"].is_string());
    let (_, resumed) = client.call(102, "search_status", json!({"job_id":partial["job_id"],"wait_ms":2000})).await;
    assert_eq!(resumed["result"], final_result["result"]);
    client.close().await;
}

#[tokio::test]
async fn progressive_search_routes_through_mcp_without_replacing_blocking_search() {
    let mut client = Client::start();
    let (failed, start) = client.call(1, "search_start", json!({"search":{"query":"Shogun","sources":["fixture"]},"analysis":{"target":{"title":"Shogun"}},"max_results":2,"view":"compact"})).await;
    assert!(!failed, "{start}");
    assert!(start["job_id"].is_string());
    let mut value = start.clone();
    for id in 2..100 {
        let (failed, snapshot) = client.call(id,"search_status",json!({"job_id":start["job_id"]})).await;
        assert!(!failed, "{snapshot}");
        value = snapshot;
        if value["done"] == true { break; }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(value["state"],"completed");
    assert_eq!(value["result"]["results"].as_array().unwrap().len(),2);
    assert_eq!(value["result"]["summary"]["total"],31);
    let (failed, full) = client.call(100, "search_status", json!({"job_id":start["job_id"],"view":"full"})).await;
    assert!(!failed, "{full}");
    assert_eq!(full["result"]["results"].as_array().unwrap().len(), 2);
    for (left, right) in value["result"]["results"].as_array().unwrap().iter()
        .zip(full["result"]["results"].as_array().unwrap()) {
        for key in ["title", "eligibility", "size_bytes", "seeders"] {
            assert_eq!(left[key], right[key]);
        }
        let mut expected_reference = right["reference"].clone();
        let expected_hash = expected_reference.as_object_mut().unwrap().remove("info_hash_v1").unwrap();
        let uri = expected_reference["uri"].as_str().unwrap();
        assert_eq!(uri, format!("magnet:?xt=urn:btih:{}", expected_hash.as_str().unwrap()));
        assert_eq!(left["reference"], expected_reference);
    }
    let (failed, _) = client.call(101,"search_status",json!({"job_id":"absent"})).await;
    assert!(failed);
    client.close().await;
}
