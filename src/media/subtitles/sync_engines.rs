//! Launch configured synchronization engines within a shared deadline.
use serde_json::{Value, json};
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

pub(super) const UNAVAILABLE: &str = "Configure LAPSE or install alass for auto; ffsubsync and autosubsync remain explicitly selectable";
const LOG_LIMIT: usize = 65_536;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Engine {
    Lapse,
    Alass,
    Ffsubsync,
    Autosubsync,
}
impl Engine {
    pub(super) fn parse(tool: &str) -> Option<Self> {
        Some(match tool {
            "lapse" => Self::Lapse,
            "alass" => Self::Alass,
            "ffsubsync" => Self::Ffsubsync,
            "autosubsync" => Self::Autosubsync,
            _ => return None,
        })
    }
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Lapse => "lapse",
            Self::Alass => "alass",
            Self::Ffsubsync => "ffsubsync",
            Self::Autosubsync => "autosubsync",
        }
    }
}

pub(super) struct Installed {
    pub engine: Engine,
    program: PathBuf,
    arguments: Vec<OsString>,
}

pub(super) async fn discover(
    engines: &[Engine],
    profile: &Path,
    skill: &Path,
    python: &Path,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Vec<Installed>, (&'static str, &'static str)> {
    let settings = match tokio::fs::File::open(profile.join("sync-engines.json")).await {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| ("OSError", "OSError"))?;
            if bytes.len() > 1024 * 1024 {
                return Err(("OSError", "OSError"));
            }
            serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
                .map_err(|_| ("JSONDecodeError", "JSONDecodeError"))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(_) => return Err(("OSError", "OSError")),
    };
    let mut installed = Vec::new();
    for &engine in engines {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            break;
        }
        if let Some(configured) = settings.get(engine.name()).filter(|v| !v.is_null()) {
            let argv = configured
                .as_array()
                .filter(|v| !v.is_empty())
                .and_then(|v| {
                    v.iter()
                        .map(|v| v.as_str().filter(|s| !s.is_empty() && !s.contains('\0')))
                        .collect::<Option<Vec<_>>>()
                })
                .ok_or((
                    "ValueError",
                    "Sync engine command must be a nonempty argv array",
                ))?;
            let program = PathBuf::from(argv[0]);
            if !program.is_absolute() || !program.is_file() || !native_executable(&program) {
                return Err((
                    "ValueError",
                    "Sync engine command must start with an existing absolute executable",
                ));
            }
            installed.push(Installed {
                engine,
                program,
                arguments: argv[1..].iter().copied().map(OsString::from).collect(),
            });
            continue;
        }
        let program = match engine {
            Engine::Lapse => None,
            Engine::Alass => {
                let root = skill.join("bin/alass-windows64");
                ["alass-cli.exe", "alass.exe"]
                    .into_iter()
                    .find_map(|name| {
                        [root.join(name), root.join("bin").join(name)]
                            .into_iter()
                            .find(|path| path.is_file())
                    })
                    .or_else(|| find_program(&["alass-cli", "alass"]))
            }
            Engine::Ffsubsync => find_program(&["ffsubsync", "ffs"]),
            Engine::Autosubsync => find_program(&["autosubsync"]),
        };
        if let Some(program) = program {
            installed.push(Installed {
                engine,
                program,
                arguments: Vec::new(),
            });
        } else if engine == Engine::Ffsubsync {
            // ffsubsync may be installed as a module in the configured Python.
            // Probe only that optional engine, leaving all orchestration native.
            let check=invoke(python,&["-c".into(),"import importlib.util,sys; sys.exit(0 if importlib.util.find_spec('ffsubsync') else 1)".into()],
                deadline.min(Instant::now()+Duration::from_secs(5)),cancel).await;
            if matches!(check,Process::Exited(code,..) if code.success()) {
                installed.push(Installed {
                    engine,
                    program: python.to_owned(),
                    arguments: vec![
                        "-c".into(),
                        "import sys; from ffsubsync import main; sys.exit(main())".into(),
                    ],
                });
            }
        }
    }
    Ok(installed)
}

fn find_program(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    names.iter().find_map(|name| {
        std::env::split_paths(&path)
            .map(|directory| {
                directory.join(if cfg!(windows) {
                    format!("{name}.exe")
                } else {
                    (*name).to_owned()
                })
            })
            .find(|path| path.is_file())
    })
}

fn native_executable(path: &Path) -> bool {
    !path
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
}

impl Installed {
    fn arguments(
        &self,
        reference: &Path,
        source: &Path,
        destination: &Path,
        stream: Option<&str>,
        video: bool,
    ) -> Result<Vec<OsString>, &'static str> {
        let replacements = [
            ("{reference}", reference),
            ("{subtitle}", source),
            ("{output}", destination),
        ];
        let mut argv = self.arguments.clone();
        match self.engine {
            Engine::Lapse => {
                if replacements
                    .iter()
                    .any(|(marker, _)| !argv.iter().any(|arg| arg == *marker))
                {
                    return Err(
                        "Configured lapse argv must include {reference}, {subtitle} and {output}",
                    );
                }
                for arg in &mut argv {
                    if let Some((_, path)) = replacements
                        .iter()
                        .find(|(marker, _)| arg.as_os_str() == OsStr::new(marker))
                    {
                        *arg = path.as_os_str().to_owned();
                    }
                }
            }
            Engine::Alass | Engine::Autosubsync => argv
                .extend([reference, source, destination].map(|path| path.as_os_str().to_owned())),
            Engine::Ffsubsync => {
                argv.extend([
                    reference.as_os_str().to_owned(),
                    "-i".into(),
                    source.as_os_str().to_owned(),
                    "-o".into(),
                    destination.as_os_str().to_owned(),
                ]);
                if video {
                    let stream = stream.unwrap_or("a:0");
                    argv.extend(["--reference-stream".into(), stream.into()]);
                    if stream.starts_with("a:") {
                        argv.extend(["--vad".into(), "webrtc".into()]);
                    }
                }
            }
        }
        Ok(argv)
    }

    pub(super) async fn run(
        &self,
        reference: &Path,
        source: &Path,
        destination: &Path,
        stream: Option<&str>,
        video: bool,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Process, &'static str> {
        let args = self.arguments(reference, source, destination, stream, video)?;
        Ok(invoke(&self.program, &args, deadline, cancel).await)
    }
}

pub(super) enum Process {
    Exited(ExitStatus, Vec<u8>, Vec<u8>),
    Unavailable,
    TimedOut,
    Cancelled,
}

pub(super) async fn invoke(
    executable: &Path,
    args: &[OsString],
    deadline: Instant,
    cancel: &CancellationToken,
) -> Process {
    if cancel.is_cancelled() {
        return Process::Cancelled;
    }
    if Instant::now() >= deadline {
        return Process::TimedOut;
    }
    let mut command = Command::new(executable);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    #[cfg(unix)]
    command.process_group(0);
    let Ok(mut child) = command.spawn() else {
        return Process::Unavailable;
    };
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let wait = async { tokio::join!(child.wait(), tail(stdout), tail(stderr)) };
    let result = tokio::select! {
        biased;
        _=cancel.cancelled()=>Process::Cancelled,
        exit=tokio::time::timeout_at(deadline,wait)=>match exit {
            Ok((Ok(status),Ok(out),Ok(err)))=>Process::Exited(status,out,err),
            Ok(_)=>Process::Unavailable,
            Err(_)=>Process::TimedOut,
        },
    };
    if !matches!(result, Process::Exited(..)) {
        if let Some(pid) = child.id() {
            #[cfg(windows)]
            let (program, arguments) = (
                "taskkill.exe",
                vec!["/PID".into(), pid.to_string(), "/T".into(), "/F".into()],
            );
            #[cfg(not(windows))]
            let (program, arguments) =
                ("kill", vec!["-KILL".into(), "--".into(), format!("-{pid}")]);
            let mut stop = Command::new(program);
            stop.args(arguments)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            #[cfg(windows)]
            stop.creation_flags(0x0800_0000);
            let _ = tokio::time::timeout(Duration::from_secs(5), stop.status()).await;
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    result
}

async fn tail(mut stream: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut buffer = [0; 8192];
    let mut bytes = Vec::new();
    loop {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            return Ok(bytes);
        }
        let excess = (bytes.len() + count).saturating_sub(LOG_LIMIT);
        if excess > 0 {
            bytes.drain(..excess);
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
}

pub(super) fn lapse_assessment(stdout: &[u8], stderr: &[u8]) -> Value {
    let out = String::from_utf8_lossy(stdout);
    let err = String::from_utf8_lossy(stderr);
    for line in out.lines().rev().chain(err.lines().rev()) {
        let Ok(body) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(verdict) = body["verdict"].as_str() else {
            continue;
        };
        let mut result =
            json!({"verdict":verdict,"source":"lapse_engine","whole_track_verified":false});
        for key in ["sigma", "agreement", "confidence", "margin"] {
            if body[key].as_f64().is_some_and(f64::is_finite) {
                result[key] = body[key].clone();
            }
        }
        return result;
    }
    json!({"verdict":"not_reported","source":"lapse_engine","whole_track_verified":false})
}
