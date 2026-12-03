#![cfg(windows)]

use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

fn monitor(profile: &Path, arguments: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_torrentx"))
        .env("TORRENTX_CONFIG_DIR", profile)
        .arg("--python")
        .arg(profile.join("absent-python.exe"))
        .arg("monitor")
        .args(arguments)
        .output()
        .unwrap()
}

fn check(profile: &Path) -> Value {
    let output = monitor(profile, &["check"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["search_performed"], false);
    assert_eq!(value["download_submitted"], false);
    value["results"][0].clone()
}

#[test]
fn confirmed_watchers_close_gaps_and_mismatched_watchers_keep_the_episode_pending() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    let records = profile.join("torrentx-execution");
    fs::create_dir(&records).unwrap();
    let download = "a".repeat(32);
    let first = "b".repeat(32);
    let second = "c".repeat(32);
    let fixture = json!({
        "tracked_shows":[{"title":"Chosen show","season":2,"episodes_per_drop":2,
            "source_type":"private_tracker","tracker_name":"Selected tracker","tracker_extension":"preserve",
            "last_downloaded_episode":0,
            "pending_downloads":[{"episode":1,"download_job_id":download,"watch_job_id":first},
                                 {"episode":2,"download_job_id":download,"watch_job_id":second}]}],
        "private_trackers":[{"name":"Selected tracker","passkey":"fixture-only-secret"}]
    });
    let config = profile.join("tracked_series.json");
    fs::write(&config, serde_json::to_vec(&fixture).unwrap()).unwrap();
    let receipt = |id: &str, owner: &str| {
        let value = json!({"operation":"download_watch","result":{"state":"completed",
            "completion_confirmed":true,"download_job_id":owner}});
        fs::write(
            records.join(format!("{id}.json")),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
    };
    receipt(&first, &"d".repeat(32));
    receipt(&second, &download);
    let pending = check(profile);
    assert_eq!(pending["episodes"], json!([]));
    assert_eq!(pending["retryable_episodes"], json!([1]));
    assert_eq!(pending["source_policy"]["use_debrid"], false);
    assert_eq!(pending["source_policy"]["keep_seeding"], true);
    let read = || serde_json::from_slice::<Value>(&fs::read(&config).unwrap()).unwrap();
    assert_eq!(read()["tracked_shows"][0]["last_downloaded_episode"], 0);
    assert_eq!(read()["tracked_shows"][0]["completed_episodes"], json!([2]));

    receipt(&first, &download);
    assert_eq!(check(profile)["episodes"], json!([3, 4]));
    let result = read();
    assert_eq!(result["tracked_shows"][0]["last_downloaded_episode"], 2);
    assert_eq!(result["tracked_shows"][0]["tracker_extension"], "preserve");
    assert_eq!(result["private_trackers"], fixture["private_trackers"]);
    let listing = monitor(profile, &["list"]);
    assert!(listing.status.success());
    assert!(!String::from_utf8_lossy(&listing.stdout).contains("fixture-only-secret"));
}
