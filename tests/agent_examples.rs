//! Check the shipped JSON examples against the same contracts used at runtime.
use std::{fs, path::Path};
use torrent_search::{agent::AgentRequest, comparison::MediaAnalysisRequest};

#[test]
fn shipped_examples_validate_with_the_runtime_types() {
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let mut checked = 0;
    for entry in fs::read_dir(examples).unwrap() {
        let file = entry.unwrap().path();
        if file.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let input = fs::read(&file).unwrap();
        let path = file.display();
        if file.file_name().and_then(|name| name.to_str()) == Some("media-analysis.json") {
            let analysis: MediaAnalysisRequest =
                serde_json::from_slice(&input).unwrap_or_else(|error| panic!("{path}: {error}"));
            analysis
                .validate()
                .unwrap_or_else(|error| panic!("{path}: {error}"));
        } else {
            let request: AgentRequest =
                serde_json::from_slice(&input).unwrap_or_else(|error| panic!("{path}: {error}"));
            request
                .validate()
                .unwrap_or_else(|error| panic!("{path}: {error}"));
        }
        checked += 1;
    }
    assert!(checked > 0, "No JSON examples were validated");
}
