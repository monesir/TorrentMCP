use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

fn setup(directory: &Path, arguments: &[&str], key: Option<&str>) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_torrentx"))
        .args(["setup", "--media"])
        .args(arguments)
        .env("TORRENTX_CONFIG_DIR", directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(key) = key {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(key.as_bytes())
            .unwrap();
    }
    child.wait_with_output().unwrap()
}

fn config(directory: &Path) -> Value {
    serde_json::from_slice(&fs::read(directory.join("debrid.json")).unwrap()).unwrap()
}

#[test]
fn updates_preferred_player_and_provider_without_overwriting_other_keys() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("debrid.json");
    fs::write(
        &path,
        json!({"default_service":"realdebrid","default_player":"mpc","idm_path":"custom.exe",
               "services":{"realdebrid":{"api_key":"keep-rd"},"torbox":{"name":"Keep name","api_key":"old-key"}}})
            .to_string(),
    )
    .unwrap();
    let output = setup(
        temp.path(),
        &[
            "--provider",
            "torbox",
            "--player",
            "mpv",
            "--downloader",
            "aria2",
            "--key-stdin",
        ],
        Some("new-key-from-stdin\r\n"),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("new-key-from-stdin"));
    }
    let current = config(temp.path());
    assert_eq!(current["default_service"], "torbox");
    assert_eq!(current["default_player"], "mpv");
    assert_eq!(current["default_downloader"], "aria2");
    assert_eq!(current["idm_path"], "custom.exe");
    assert_eq!(
        current["services"]["torbox"],
        json!({"name":"Keep name","api_key":"new-key-from-stdin"})
    );
    assert_eq!(current["services"]["realdebrid"]["api_key"], "keep-rd");
    assert!(
        setup(temp.path(), &["--player", "vlc"], None)
            .status
            .success()
    );
    assert_eq!(config(temp.path())["services"], current["services"]);
}

#[test]
fn preserves_legacy_realdebrid_preferences_when_creating_new_profile() {
    let temp = tempfile::tempdir().unwrap();
    let legacy = br#"{"api_key":"legacy-test","idm_path":"saved.exe","default_downloader":"idm"}"#;
    let source = temp.path().join("realdebrid.json");
    fs::write(&source, legacy).unwrap();
    assert!(
        setup(temp.path(), &["--player", "vlc"], None)
            .status
            .success()
    );
    let current = config(temp.path());
    assert_eq!(current["services"]["realdebrid"]["api_key"], "legacy-test");
    assert_eq!(current["default_service"], "realdebrid");
    assert_eq!(current["default_downloader"], "idm");
    assert_eq!(current["idm_path"], "saved.exe");
    assert_eq!(current["default_player"], "vlc");
    assert_eq!(fs::read(source).unwrap(), legacy);
}

#[test]
fn invalid_configuration_and_invalid_key_input_do_not_write() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("debrid.json");
    fs::write(&path, b"{broken").unwrap();
    assert!(
        !setup(temp.path(), &["--player", "mpc"], None)
            .status
            .success()
    );
    assert_eq!(fs::read(&path).unwrap(), b"{broken");
    fs::write(&path, b"{}").unwrap();
    assert!(
        !setup(
            temp.path(),
            &["--provider", "torbox", "--key-stdin"],
            Some("key\nsecond\n")
        )
        .status
        .success()
    );
    assert_eq!(fs::read(path).unwrap(), b"{}");
}

#[test]
fn selecting_no_provider_is_saved_on_a_fresh_install() {
    let temp = tempfile::tempdir().unwrap();
    assert!(
        setup(temp.path(), &["--provider", "none"], None)
            .status
            .success()
    );
    assert_eq!(config(temp.path())["default_service"], "none");
}
