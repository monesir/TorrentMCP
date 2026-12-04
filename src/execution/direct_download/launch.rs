use super::Config;
use crate::execution::{aria2_completion, local_job, storage, windows_process::quote_windows};
use data_encoding::BASE64;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

const QBIT: &str = r"C:\Program Files\qBittorrent\qbittorrent.exe";
const IDM: &str = r"C:\Program Files (x86)\Internet Download Manager\IDMan.exe";
const CREATE_NO_WINDOW: u32 = 0x08000000;

pub(super) async fn send(
    url: &str,
    requested: &str,
    directory: &Path,
    filename: Option<&str>,
    config: &Config,
    magnet: bool,
    torbox: bool,
    cancel: &CancellationToken,
) -> Value {
    let requested = if requested.is_empty() {
        "aria2".to_owned()
    } else {
        requested.to_ascii_lowercase()
    };
    let directory_arg = directory.as_os_str().to_owned();
    if cancel.is_cancelled() {
        return json!({"state":"cancelled"});
    }
    let mut client = requested.as_str();
    if matches!(client, "qbittorrent" | "qbit") {
        let program = Path::new(QBIT);
        if program.is_file() {
            return desktop(
                program,
                vec![url.into()],
                "qBittorrent",
                &requested,
                filename,
            );
        }
        client = "aria2";
    }
    match client {
        "aria2" => {
            aria2(
                url,
                directory,
                filename,
                &requested,
                magnet,
                torbox,
                config.profile.as_deref(),
                cancel,
            )
            .await
        }
        "idm" => {
            let program = config
                .idm
                .as_deref()
                .filter(|path| path.is_file())
                .unwrap_or(Path::new(IDM));
            let mut args = vec!["/d".into(), url.into(), "/p".into(), directory_arg];
            if let Some(name) = filename {
                args.extend(["/f".into(), name.into()]);
            }
            args.push("/n".into());
            desktop(program, args, "IDM", &requested, filename)
        }
        "fdm" => match config.fdm.as_deref() {
            Some(program) => desktop(program, vec![url.into()], "FDM", &requested, filename),
            None => failed(&requested, filename),
        },
        _ => failed(&requested, filename),
    }
}

fn configured_program(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

fn desktop(
    program: &Path,
    argv: Vec<OsString>,
    client: &str,
    requested: &str,
    filename: Option<&str>,
) -> Value {
    if !program.is_file() || command(program, &argv).spawn().is_err() {
        return failed(requested, filename);
    }
    json!({"filename":filename,"client":client,"state":"submitted"})
}

fn command(program: &Path, argv: &[OsString]) -> Command {
    let mut command = Command::new(program);
    command
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

pub(super) fn aria2_filename(name: &str) -> Option<String> {
    let name = name
        .chars()
        .map(|c| {
            if c < '\u{20}' || "\\/:*?\"<>|&^%`$;".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect::<String>()
        .trim_matches([' ', '.'])
        .to_owned();
    (!name.is_empty()).then_some(name)
}

pub(super) fn aria2_arguments(
    url: &str,
    directory: &Path,
    filename: Option<&str>,
    magnet: bool,
    torbox: bool,
) -> (Vec<OsString>, Option<String>) {
    let name = filename.and_then(aria2_filename);
    let connections = if torbox { "4" } else { "16" };
    let mut argv = [
        "-s",
        connections,
        "-x",
        connections,
        "-k",
        "1M",
        "-j",
        "4",
        "-c",
        "--file-allocation=none",
        "--auto-file-renaming=false",
        "-d",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    argv.extend([directory.as_os_str().to_owned(), url.into()]);
    if let Some(name) = &name {
        argv.extend(["-o".into(), name.into()]);
    }
    argv.push("--async-dns=false".into());
    if !magnet {
        argv.extend(["--follow-torrent=false".into(), "--follow-metalink=false".into()]);
    }
    (argv, name)
}

async fn aria2(
    url: &str,
    directory: &Path,
    filename: Option<&str>,
    requested: &str,
    magnet: bool,
    torbox: bool,
    profile: Option<&Path>,
    cancel: &CancellationToken,
) -> Value {
    let Some(executable) = configured_program("aria2c.exe") else {
        return failed(requested, filename);
    };
    let (argv, actual_name) = aria2_arguments(url, directory, filename, magnet, torbox);
    if !magnet && let Some(name) = actual_name {
        return submit_with_proof(
            &executable,
            &argv,
            &directory.join(name),
            profile,
            filename,
            cancel,
        )
        .await;
    }
    let claim = send_wmi(&executable, &argv, cancel).await;
    let (pid, method) = match claim {
        Wmi::Accepted(pid) => (pid, "wmi"),
        Wmi::Rejected => {
            if cancel.is_cancelled() {
                return json!({"state":"cancelled"});
            }
            let Ok(child) = command(&executable, &argv)
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
            else {
                return failed(requested, filename);
            };
            (child.id().expect("spawned aria2 process ID"), "process")
        }
        Wmi::Unknown => {
            let mut attempt = failed(requested, filename);
            attempt["side_effects_unknown"] = json!(true);
            attempt["error"] = json!({"code":"downloader_acknowledgement_uncertain",
                "message":"Aria2 launch acknowledgement was unavailable. Check the downloader before submitting again."});
            return attempt;
        }
    };
    json!({"filename":filename,"client":"Aria2","state":"submitted",
        "process_id":pid,"launch_method":method})
}

async fn submit_with_proof(
    downloader: &Path,
    args: &[OsString],
    target: &Path,
    profile: Option<&Path>,
    filename: Option<&str>,
    cancel: &CancellationToken,
) -> Value {
    let (Some(profile), Ok(program), Ok(supervisor)) = (
        profile.and_then(|path| path.canonicalize().ok()),
        downloader.canonicalize(),
        std::env::current_exe(),
    ) else {
        return failed("Aria2", filename);
    };
    let Some(parent) = target.parent().and_then(|p| p.canonicalize().ok()) else {
        return failed("Aria2", filename);
    };
    let Some(name) = target.file_name() else {
        return failed("Aria2", filename);
    };
    let target = storage::display_path(&parent.join(name));
    let id = local_job::next_job_id();
    let path = aria2_completion::record_path(&profile, &id).expect("generated proof ID");
    let mut command_line: Vec<OsString> = vec![
        "aria2-worker".into(),
        profile.into_os_string(),
        id.clone().into(),
        target.clone().into(),
        program.into_os_string(),
        "--".into(),
    ];
    command_line.extend_from_slice(args);
    let method = match send_wmi(&supervisor, &command_line, cancel).await {
        Wmi::Accepted(_) => "wmi",
        Wmi::Rejected => {
            if cancel.is_cancelled() {
                return json!({"state":"cancelled"});
            }
            if command(&supervisor, &command_line)
                .creation_flags(CREATE_NO_WINDOW | 0x0000_0200)
                .spawn()
                .is_err()
            {
                return failed("Aria2", filename);
            }
            "process"
        }
        Wmi::Unknown => "unknown",
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Some(proof)) = aria2_completion::read(&path)
            && proof["target_path"].as_str() == Some(target.as_str())
        {
            if proof["state"] == "launch_failed" {
                return failed("Aria2", filename);
            }
            if let Some(pid) = proof["process_id"].as_u64() {
                return json!({"filename":filename,"client":"Aria2","state":"submitted",
                    "process_id":pid,"launch_method":method,"target_path":target,"completion_proof_id":id});
            }
        }
        if cancel.is_cancelled() || tokio::time::Instant::now() >= deadline {
            let mut receipt = failed("Aria2", filename);
            receipt["completion_proof_id"] = json!(id);
            receipt["side_effects_unknown"] = json!(true);
            receipt["error"] = json!({"code":"downloader_acknowledgement_uncertain",
                "message":"Aria2 launch acknowledgement was unavailable. Check the downloader before submitting again."});
            return receipt;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn failed(client: &str, filename: Option<&str>) -> Value {
    json!({"filename":filename,"client":client,"state":"failed"})
}

#[derive(Debug, Eq, PartialEq)]
enum Wmi {
    Accepted(u32),
    Rejected,
    Unknown,
}

fn wmi_acknowledgement(success: bool, stdout: &[u8]) -> Wmi {
    if !success {
        return Wmi::Unknown;
    }
    let Ok(body) = serde_json::from_slice::<Value>(stdout) else {
        return Wmi::Unknown;
    };
    match (body["ReturnValue"].as_u64(), body["ProcessId"].as_u64()) {
        (Some(0), Some(pid @ 1..=4_294_967_295)) => Wmi::Accepted(pid as u32),
        (Some(code), None | Some(0)) if code != 0 => Wmi::Rejected,
        _ => Wmi::Unknown,
    }
}

async fn send_wmi(executable: &Path, argv: &[OsString], cancel: &CancellationToken) -> Wmi {
    if cancel.is_cancelled() {
        return Wmi::Rejected;
    }
    let shell = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .map(|root| root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
    let Some(shell) = shell.filter(|p| p.is_file()) else {
        return Wmi::Rejected;
    };
    let windows_command = std::iter::once(executable.as_os_str())
        .chain(argv.iter().map(OsString::as_os_str))
        .map(|arg| arg.to_str().map(quote_windows))
        .collect::<Option<Vec<_>>>();
    let Some(arguments) = windows_command else {
        return Wmi::Rejected;
    };
    let encoded = BASE64.encode(arguments.join(" ").as_bytes());
    let script = format!(
        r#"$ErrorActionPreference='Stop'; $result=Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{CommandLine=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}'))}}; $result | Select-Object ReturnValue,ProcessId | ConvertTo-Json -Compress"#
    );
    let mut command = Command::new(shell);
    command
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let Ok(child) = command.spawn() else {
        return Wmi::Rejected;
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Wmi::Unknown,
        result = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output()) => match result {
            Ok(Ok(output)) => wmi_acknowledgement(output.status.success(), &output.stdout),
            _ => Wmi::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_windows_directory_arguments_and_url() {
        let path = Path::new(r"C:\Videos and shows\");
        let url = "https://fixture.invalid/a?q=A%20B&signed=x";
        let (argv, name) = aria2_arguments(url, path, Some("نسخة&x$.mp4"), false, false);
        assert_eq!(argv[12], path.as_os_str());
        assert_eq!(argv[13], url);
        assert_eq!(name.as_deref(), Some("نسخة_x_.mp4"));
        assert_eq!(
            quote_windows(path.to_str().unwrap()),
            r#""C:\Videos and shows\\""#
        );
        assert!(argv.iter().any(|arg| arg == "--async-dns=false"));
        assert!(argv.iter().any(|arg| arg == "--follow-torrent=false"));
        assert!(argv.iter().any(|arg| arg == "--follow-metalink=false"));
    }

    #[test]
    fn identified_torbox_download_limits_parallel_connections() {
        let (args, _) = aria2_arguments("https://cdn.invalid/file", Path::new(r"C:\Videos"), None, false, true);
        assert_eq!(args[1], "4");
        assert_eq!(args[3], "4");
        let (args, _) = aria2_arguments("magnet:?xt=urn:btih:example", Path::new(r"C:\Videos"), None, true, false);
        assert!(!args.iter().any(|arg| arg == "--follow-torrent=false"));
    }

    #[test]
    fn takes_wmi_acknowledgement_only_from_actual_numeric_result() {
        assert_eq!(
            wmi_acknowledgement(true, br#"{"ReturnValue":0,"ProcessId":123}"#),
            Wmi::Accepted(123)
        );
        assert_eq!(
            wmi_acknowledgement(true, br#"{"ReturnValue":9,"ProcessId":null}"#),
            Wmi::Rejected
        );
        for value in [
            b"bad".as_slice(),
            br#"{"ReturnValue":0,"ProcessId":null}"#,
            br#"{"ReturnValue":0,"ProcessId":"2"}"#,
        ] {
            assert_eq!(wmi_acknowledgement(true, value), Wmi::Unknown);
        }
    }
}
