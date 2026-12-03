use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn agent_setup_and_declining_warp_do_not_enroll_a_device() {
    let temp = tempfile::tempdir().unwrap();
    let exe = temp.path().join(if cfg!(windows) {
        "torrentx.exe"
    } else {
        "torrentx"
    });
    fs::copy(env!("CARGO_BIN_EXE_torrentx"), &exe).unwrap();
    let runtime = temp.path().join("runtime/search");
    let home = temp.path().join("home");
    let agents = home.join(".gemini/config");
    let config = temp.path().join("torrentx-config");
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(&agents).unwrap();
    // These fixtures make the setup offer WARP. Any attempt to execute them
    // would fail, so the test cannot register on the network.
    for program in ["wgcf", "wireproxy"] {
        let name = if cfg!(windows) {
            format!("{program}.exe")
        } else {
            program.into()
        };
        fs::write(runtime.join(name), b"test fixture").unwrap();
    }

    let launch = || {
        let mut command = Command::new(&exe);
        command
            .args(["setup", "--client", "antigravity", "--no-skill"])
            .env("USERPROFILE", &home)
            .env("HOME", &home)
            .env("APPDATA", home.join("AppData/Roaming"))
            .env("TORRENTX_CONFIG_DIR", &config)
            .env_remove("TORRENTX_WARP_PROFILE");
        command
    };

    let setup = launch().arg("--yes").output().unwrap();
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );
    assert!(agents.join("mcp_config.json").is_file());
    assert!(!config.exists());

    let missing_consent = launch().args(["--yes", "--enable-warp"]).output().unwrap();
    assert!(!missing_consent.status.success());
    assert!(String::from_utf8_lossy(&missing_consent.stderr).contains("--accept-warp-terms"));
    assert!(!config.exists());

    let mut declined = launch()
        .arg("--enable-warp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    declined.stdin.take().unwrap().write_all(b"n\n").unwrap();
    let declined = declined.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&declined.stderr);
    assert!(declined.status.success(), "{stderr}");
    assert!(stderr.contains("https://www.cloudflare.com/application/terms/"));
    assert!(stderr.contains("WARP setup skipped."));
    assert!(!config.exists());
}
