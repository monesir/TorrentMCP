use super::Config;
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
        "aria2" => aria2(url, directory, filename, &requested, magnet, cancel).await,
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

fn aria2_arguments(
    url: &str,
    directory: &Path,
    filename: Option<&str>,
) -> (Vec<OsString>, Option<String>) {
    let name = filename
        .map(|name| {
            name.chars()
                .map(|c| {
                    if c < '\u{20}' || "\\/:*?\"<>|&^%`$;".contains(c) {
                        '_'
                    } else {
                        c
                    }
                })
                .collect::<String>()
                .trim_matches([' ', '.'])
                .to_owned()
        })
        .filter(|name| !name.is_empty());
    let mut argv = [
        "-s",
        "16",
        "-x",
        "16",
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
    (argv, name)
}

async fn aria2(
    url: &str,
    directory: &Path,
    filename: Option<&str>,
    requested: &str,
    magnet: bool,
    cancel: &CancellationToken,
) -> Value {
    let Some(executable) = configured_program("aria2c.exe") else {
        return failed(requested, filename);
    };
    let (argv, actual_name) = aria2_arguments(url, directory, filename);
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
    let mut reply = json!({"filename":filename,"client":"Aria2","state":"submitted",
        "process_id":pid,"launch_method":method});
    if !magnet && let Some(name) = actual_name {
        let raw = directory.join(name);
        if let Ok(path) = std::path::absolute(&raw) {
            let resolved = path
                .canonicalize()
                .or_else(|_| {
                    let parent = path
                        .parent()
                        .ok_or_else(|| std::io::Error::other("Missing download directory"))?;
                    Ok::<_, std::io::Error>(
                        parent
                            .canonicalize()?
                            .join(path.file_name().unwrap_or_default()),
                    )
                })
                .unwrap_or(path);
            reply["target_path"] = json!(super::super::storage::display_path(&resolved));
        }
    }
    reply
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

fn quote_windows(arg: &str) -> String {
    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for character in arg.chars() {
        if character == '\\' {
            backslashes += 1;
            continue;
        }
        let escapes = if character == '"' {
            backslashes * 2 + 1
        } else {
            backslashes
        };
        quoted.extend(std::iter::repeat_n('\\', escapes));
        quoted.push(character);
        backslashes = 0;
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_windows_directory_arguments_and_url() {
        let path = Path::new(r"C:\Videos and shows\");
        let url = "https://fixture.invalid/a?q=A%20B&signed=x";
        let (argv, name) = aria2_arguments(url, path, Some("نسخة&x$.mp4"));
        assert_eq!(argv[12], path.as_os_str());
        assert_eq!(argv[13], url);
        assert_eq!(name.as_deref(), Some("نسخة_x_.mp4"));
        assert_eq!(
            quote_windows(path.to_str().unwrap()),
            r#""C:\Videos and shows\\""#
        );
        assert!(argv.iter().any(|arg| arg == "--async-dns=false"));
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
