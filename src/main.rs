use clap::{Args, Parser, Subcommand, ValueEnum};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use torrent_search::{
    SearchEngine, SearchError, SearchLimits, SearchRequest,
    sources::{native::SourceBackend, qbit::load_sources},
};

#[derive(Parser)]
#[command(
    name = "torrentx",
    version,
    about = "Local torrent search; no qBittorrent installation required"
)]
struct Cli {
    #[arg(long, global = true, value_enum, default_value_t = SourceBackend::Auto)]
    source_backend: SourceBackend,
    /// Compatibility override for the original LimeTorrents comparison command.
    #[arg(long, global = true, value_enum)]
    limetorrents_backend: Option<LimeTorrentsBackend>,
    #[arg(
        long,
        global = true,
        help = "Resource directory (defaults to resources beside the executable)"
    )]
    assets: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        help = "Explicit Python executable for development; release bundles its own"
    )]
    python: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        help = "Explicit ffprobe executable; release bundles its own"
    )]
    ffprobe: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        help = "Independent rqbit executable; defaults to runtime/torrent/rqbit.exe"
    )]
    rqbit: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        help = "Temporary inspection session directory; pieces are automatically cleaned, metadata is reused"
    )]
    torrent_cache: Option<PathBuf>,
    #[arg(long, global = true, help = "Print a versioned JSON result")]
    json: bool,
    #[command(subcommand)]
    command: Action,
}

#[derive(Clone, Copy, ValueEnum)]
enum LimeTorrentsBackend {
    Python,
    Rust,
}

#[derive(Clone, Copy, ValueEnum)]
enum ReportFormat {
    Json,
    Markdown,
}

#[derive(Subcommand)]
enum Action {
    /// One versioned JSON request from a file or stdin; JSON response on stdout.
    Agent {
        #[arg(long)]
        request: Option<PathBuf>,
        #[arg(long, value_enum, default_value_t = ReportFormat::Json)]
        format: ReportFormat,
        #[arg(
            long,
            help = "Write report to a new file; existing files are preserved"
        )]
        output: Option<PathBuf>,
        #[arg(
            long,
            help = "Run in this process even when a daemon with the same configuration is running"
        )]
        no_daemon: bool,
    },
    /// Keep sources loaded and the torrent session warm; `agent` forwards to it.
    Serve {
        #[arg(
            long,
            default_value_t = 10,
            value_parser = clap::value_parser!(u64).range(1..=1440),
            help = "Stop rqbit after this many minutes without torrent work; it restarts on demand"
        )]
        idle_minutes: u64,
    },
    /// Serve MCP on stdin/stdout: every agent operation as a tool, with a warm torrent session.
    Mcp {
        #[arg(
            long,
            default_value_t = 10,
            value_parser = clap::value_parser!(u64).range(1..=1440),
            help = "Stop rqbit after this many minutes without torrent work; it restarts on demand"
        )]
        idle_minutes: u64,
    },
    /// Register `torrentx mcp` with the agents installed here (Claude Code, Codex, Antigravity, ...).
    Setup {
        #[arg(
            long = "client",
            value_delimiter = ',',
            help = "Only these agents: claude_code, codex, antigravity, claude_desktop, gemini_cli, cursor"
        )]
        clients: Vec<String>,
        #[arg(
            long,
            help = "Apply without asking: every agent found (or --client), with the skill"
        )]
        yes: bool,
        #[arg(long, help = "Do not install the agent skill")]
        no_skill: bool,
        #[arg(long, help = "Remove the registration and the skill instead")]
        remove: bool,
        #[arg(long, conflicts_with = "remove", help = "Set up or verify WARP for public searches")]
        enable_warp: bool,
        #[arg(
            long,
            requires = "enable_warp",
            help = "Explicitly accept Cloudflare's WARP terms for registration"
        )]
        accept_warp_terms: bool,
        #[arg(long, conflicts_with_all = ["clients", "yes", "no_skill", "remove", "enable_warp"], help = "Configure local debrid and media players without registering agents")]
        media: bool,
        #[arg(long, requires = "media", value_parser = torrent_search::setup::media::PROVIDERS)]
        provider: Option<String>,
        #[arg(long, requires = "media", value_parser = torrent_search::setup::media::PLAYERS)]
        player: Option<String>,
        #[arg(long, requires = "media", value_parser = torrent_search::setup::media::DOWNLOADERS)]
        downloader: Option<String>,
        #[arg(long, requires_all = ["media", "provider"], help = "Read the chosen provider key from stdin")]
        key_stdin: bool,
    },
    /// Track episode completion and return plans for the agent.
    #[cfg(windows)]
    Monitor {
        #[command(subcommand)]
        command: torrent_search::execution::episode_monitor::MonitorCommand,
    },
    /// Poll an existing named folder or movie watch and emit JSON Lines.
    FollowupRun {
        #[arg(value_enum)]
        kind: torrent_search::execution::FollowupKind,
        name: String,
        #[arg(long)]
        once: bool,
    },
    /// Inspect or stop the running daemon.
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
    /// Export a saved agent response or raw search report as human-readable tables.
    ExportMarkdown {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    #[cfg(windows)]
    #[command(hide = true)]
    WatchWorker { job_id: String },
    #[cfg(windows)]
    #[command(hide = true)]
    TorrentDownloadWorker { job_id: String },
    #[cfg(windows)]
    #[command(hide = true)]
    RemoteDownloadWorker { job_id: String },
    #[cfg(windows)]
    #[command(hide = true)]
    Aria2Worker {
        profile: PathBuf,
        proof_id: String,
        target: PathBuf,
        program: PathBuf,
        #[arg(last = true)]
        arguments: Vec<std::ffi::OsString>,
    },
    Sources,
    Search {
        query: String,
        #[arg(long, default_value = "all")]
        category: String,
        #[arg(long = "source", value_delimiter = ',')]
        sources: Vec<String>,
        #[command(flatten)]
        limits: Limits,
    },
    Resolve {
        #[arg(long)]
        source: String,
        uri: String,
        #[command(flatten)]
        limits: Limits,
    },
}

#[derive(Subcommand, Clone, Copy)]
enum DaemonCommand {
    /// Print the running daemon's health as JSON.
    Status,
    /// Ask the running daemon to stop and wait until it has.
    Stop,
}

#[derive(Args)]
struct Limits {
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u64).range(1..=120))]
    timeout: u64,
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=1000))]
    limit: u16,
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u8).range(1..=16))]
    parallel: u8,
}

impl Limits {
    fn into_search_limits(self) -> SearchLimits {
        SearchLimits {
            source_timeout: Duration::from_secs(self.timeout),
            parallel_sources: self.parallel.into(),
            results_per_source: self.limit.into(),
            ..SearchLimits::default()
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    // Avoid retaining every CLI mode's async state on Windows's main stack.
    match Box::pin(execute(cli)).await {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("Error: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn execute(cli: Cli) -> Result<u8, SearchError> {
    #[cfg(windows)]
    if let Action::RemoteDownloadWorker { job_id } = &cli.command {
        Box::pin(torrent_search::execution::run_remote_download_worker(job_id))
            .await
            .map_err(SearchError::Runtime)?;
        return Ok(0);
    }
    #[cfg(windows)]
    if let Action::TorrentDownloadWorker { job_id } = &cli.command {
        Box::pin(torrent_search::execution::run_torrent_download_worker(job_id))
            .await
            .map_err(SearchError::Runtime)?;
        return Ok(0);
    }
    #[cfg(windows)]
    if let Action::WatchWorker { job_id } = &cli.command {
        Box::pin(torrent_search::execution::run_watch_worker(job_id)).await.map_err(SearchError::Runtime)?;
        return Ok(0);
    }
    #[cfg(windows)]
    if let Action::Monitor { command } = cli.command {
        let result = torrent_search::execution::episode_monitor::execute(command)
            .map_err(SearchError::Runtime)?;
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(0);
    }
    #[cfg(windows)]
    if let Action::Aria2Worker { profile, proof_id, target, program, arguments } = &cli.command {
        torrent_search::execution::run_aria2_worker(profile, proof_id, target, program, arguments)
            .await
            .map_err(SearchError::Runtime)?;
        return Ok(0);
    }
    if let Action::ExportMarkdown { input, output } = &cli.command {
        let bytes = read_report(Some(input))?;
        let report: serde_json::Value = serde_json::from_slice(&bytes)?;
        let rendered = torrent_search::markdown::render(&report)?;
        write_report(&rendered, output.as_deref())?;
        return Ok(0);
    }
    if let Action::Daemon { command } = &cli.command {
        return daemon_command(*command).await;
    }
    if let Action::Setup {
        clients,
        yes,
        no_skill,
        remove,
        enable_warp,
        accept_warp_terms,
        media,
        provider,
        player,
        downloader,
        key_stdin,
    } = &cli.command
    {
        if *media {
            return torrent_search::setup::media::configure(torrent_search::setup::media::Options {
                provider: provider.clone(),
                player: player.clone(),
                downloader: downloader.clone(),
                key_stdin: *key_stdin,
            });
        }
        return setup(clients, *yes, *no_skill, *remove, *enable_warp, *accept_warp_terms).await;
    }
    let executable = std::env::current_exe()?;
    let directory = executable.parent().expect("Executable has a directory");
    let assets = cli.assets.unwrap_or_else(|| directory.join("resources"));
    let python = cli.python.unwrap_or_else(|| {
        directory.join(if cfg!(windows) {
            "runtime/python.exe"
        } else {
            "runtime/bin/python3"
        })
    });
    let ffprobe = cli.ffprobe.unwrap_or_else(|| {
        directory.join(if cfg!(windows) {
            "runtime/media/ffprobe.exe"
        } else {
            "runtime/media/ffprobe"
        })
    });
    let mut torrent_runtime = torrent_search::torrent::TorrentRuntime::bundled();
    if let Some(path) = cli.rqbit {
        torrent_runtime.rqbit = path;
    }
    if let Some(path) = cli.torrent_cache {
        torrent_runtime.cache_directory = path;
    }
    let configuration = daemon_configuration(
        &assets,
        &python,
        &ffprobe,
        &torrent_runtime,
        cli.source_backend,
        cli.limetorrents_backend,
    );
    if let Action::Agent {
        request,
        format,
        output,
        no_daemon,
    } = &cli.command
    {
        return Ok(execute_agent(
            request.as_deref(),
            &assets,
            &python,
            cli.source_backend,
            cli.limetorrents_backend,
            &ffprobe,
            &torrent_runtime,
            (!no_daemon).then_some(&configuration),
            *format,
            output.as_deref(),
        )
        .await);
    }
    if let Action::Mcp { idle_minutes } = &cli.command {
        // stdout carries the protocol; diagnostics go to stderr.
        let sources = configured_sources(
            &assets,
            &python,
            cli.source_backend,
            cli.limetorrents_backend,
        )?;
        let config = torrent_search::mcp::McpConfig {
            sources,
            ffprobe,
            runtime: torrent_runtime,
            idle: Duration::from_secs(idle_minutes * 60),
            execution: torrent_search::execution::ExecutionBridge {
                python,
                skill_directory: std::env::var_os("TORRENTX_SKILL_DIR")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| {
                        let bundled = directory.join("skills/torrentx");
                        if cfg!(debug_assertions) && !bundled.is_dir() {
                            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("skills/torrentx")
                        } else {
                            bundled
                        }
                    }),
            },
        };
        torrent_search::mcp::serve(
            config,
            tokio::io::BufReader::new(tokio::io::stdin()),
            tokio::io::stdout(),
        )
        .await?;
        return Ok(0);
    }
    if let Action::Serve { idle_minutes } = &cli.command {
        let sources = configured_sources(
            &assets,
            &python,
            cli.source_backend,
            cli.limetorrents_backend,
        )?;
        let shutdown = CancellationToken::new();
        let signal = shutdown.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                signal.cancel();
            }
        });
        let discovery = torrent_search::daemon::discovery_path();
        let config = torrent_search::daemon::DaemonConfig {
            sources,
            ffprobe,
            runtime: torrent_runtime,
            idle: Duration::from_secs(idle_minutes * 60),
            configuration,
            discovery: discovery.clone(),
        };
        torrent_search::daemon::serve(config, shutdown, |info| {
            eprintln!(
                "Daemon listening on 127.0.0.1:{} (pid {}); discovery file {}",
                info.port,
                info.pid,
                discovery.display()
            );
        })
        .await?;
        eprintln!("Daemon stopped");
        return Ok(0);
    }
    let sources = if matches!(&cli.command, Action::FollowupRun {
        kind: torrent_search::execution::FollowupKind::Folder, ..
    }) {
        Vec::new()
    } else {
        configured_sources(&assets, &python, cli.source_backend, cli.limetorrents_backend)?
    };
    let cancellation = CancellationToken::new();
    let signal = cancellation.clone();
    let interrupt = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    let result = match cli.command {
        Action::FollowupRun { kind, name, once } => {
            let completed = torrent_search::execution::run_followup(
                kind, &name, once, &sources, cancellation, |result| {
                    use std::io::Write;
                    let mut stdout = std::io::stdout().lock();
                    serde_json::to_writer(&mut stdout, &result)?;
                    stdout.write_all(b"\n")?;
                    stdout.flush()
                }
            ).await.map_err(SearchError::Runtime)?;
            Ok(if completed { 0 } else { 1 })
        }
        Action::Agent { .. }
        | Action::ExportMarkdown { .. }
        | Action::Serve { .. }
        | Action::Mcp { .. }
        | Action::Setup { .. }
        | Action::Daemon { .. } => {
            unreachable!("Handled before loading sources")
        }
        #[cfg(windows)]
        Action::WatchWorker { .. } | Action::Aria2Worker { .. } | Action::TorrentDownloadWorker { .. } | Action::RemoteDownloadWorker { .. } | Action::Monitor { .. } => unreachable!("Handled before loading sources"),
        Action::Sources => {
            let descriptors: Vec<_> = sources.iter().map(|source| source.descriptor()).collect();
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&descriptors)?);
            } else {
                for descriptor in descriptors {
                    let mut notes = Vec::new();
                    if let Some(language) = &descriptor.language {
                        notes.push(format!("language={language}"));
                    }
                    if let Some(primary) = &descriptor.alternate_of {
                        notes.push(format!("alternate_of={primary}"));
                    }
                    if descriptor.retired.is_some() {
                        notes.push("retired".into());
                    }
                    println!(
                        "{}\t{}\t{:?}\t{}\t{}",
                        descriptor.id,
                        descriptor.name,
                        descriptor.scope,
                        descriptor.categories.join(","),
                        notes.join(" ")
                    );
                }
            }
            Ok(0)
        }
        Action::Search {
            query,
            category,
            sources: selected,
            limits,
        } => {
            let engine = SearchEngine::new(sources, limits.into_search_limits())?;
            let report = engine
                .search(
                    SearchRequest {
                        query,
                        category,
                        sources: selected,
                    },
                    cancellation.clone(),
                )
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                for (index, result) in report.results.iter().enumerate() {
                    let seeds = result
                        .observations
                        .iter()
                        .filter_map(|origin| origin.seeders)
                        .max()
                        .map_or("?".into(), |count| count.to_string());
                    println!(
                        "{}\tseeds={}\t{}\n  {}",
                        index + 1,
                        seeds,
                        result.title,
                        result.reference.uri()
                    );
                }
                for source in &report.sources {
                    eprintln!(
                        "{}: {:?}; {} results; {}ms{}{}",
                        source.source_id,
                        source.status,
                        source.result_count,
                        source.elapsed_ms,
                        if source.limited {
                            "; limit reached"
                        } else {
                            ""
                        },
                        source
                            .error
                            .as_ref()
                            .map_or(String::new(), |error| format!("; {error}"))
                    );
                }
            }
            Ok(if cancellation.is_cancelled() {
                130
            } else if !report.sources.iter().any(|source| source.status.answered()) {
                1
            } else if report.partial {
                3
            } else {
                0
            })
        }
        Action::Resolve {
            source,
            uri,
            limits,
        } => {
            let engine = SearchEngine::new(sources, limits.into_search_limits())?;
            let reference = engine.resolve(&source, &uri, cancellation.clone()).await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&reference)?);
            } else {
                println!("{}", reference.uri());
            }
            Ok(0)
        }
    };
    interrupt.abort();
    result
}

/// Ask on stderr; an empty answer takes `default`, and the end of input is
/// no. For piped input; a console gets the menus below.
fn ask(question: &str, default: bool) -> std::io::Result<bool> {
    eprint!("{question} {} ", if default { "[Y/n]" } else { "[y/N]" });
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer)? == 0 {
        eprintln!();
        return Ok(false);
    }
    Ok(match answer.trim() {
        "" => default,
        answer => matches!(answer, "y" | "Y" | "yes" | "Yes"),
    })
}

/// Menus on stderr: arrows move, Space checks, Enter continues, Esc cancels.
/// None when cancelled.
fn check(prompt: &str, items: &[&str]) -> std::io::Result<Option<Vec<usize>>> {
    use dialoguer::{MultiSelect, theme::ColorfulTheme};
    Ok(MultiSelect::with_theme(&ColorfulTheme::default())
        .with_prompt(format!(
            "{prompt}: (arrows move, Space checks, Enter continues, Esc cancels)"
        ))
        .items(items)
        .defaults(&vec![true; items.len()])
        .interact_opt()?)
}

fn pick(prompt: &str, items: &[&str]) -> std::io::Result<Option<usize>> {
    use dialoguer::{Select, theme::ColorfulTheme};
    Ok(Select::with_theme(&ColorfulTheme::default())
        .with_prompt(format!("{prompt} (arrows move, Enter chooses)"))
        .items(items)
        .default(0)
        .interact_opt()?)
}

async fn setup(
    selected: &[String],
    yes: bool,
    no_skill: bool,
    remove: bool,
    enable_warp: bool,
    accept_warp_terms: bool,
) -> Result<u8, SearchError> {
    use torrent_search::setup::{
        Change, apply, clients, installed, plan,
        warp::{TERMS_URL, WarpSetup},
    };
    let exe = std::env::current_exe()?;
    let warp = if enable_warp {
        Some(WarpSetup::new(&exe)?)
    } else if !yes && !remove {
        WarpSetup::new(&exe).ok().filter(|setup| setup.needs_registration() && setup.has_registrar())
    } else {
        None
    };
    if yes && !accept_warp_terms && warp.as_ref().is_some_and(WarpSetup::needs_registration) {
        return Err(SearchError::InvalidRequest(format!(
            "Registering WARP with --yes requires --accept-warp-terms ({TERMS_URL})"
        )));
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .ok_or_else(|| SearchError::Runtime("Cannot find the home directory".into()))?;
    let app_data = std::env::var_os("APPDATA").map(PathBuf::from);
    let all = clients(&home, app_data.as_deref());
    if let Some(unknown) = selected.iter().find(|id| !all.iter().any(|c| c.id == *id)) {
        return Err(SearchError::InvalidRequest(format!(
            "Unknown agent: {unknown}"
        )));
    }
    let found: Vec<_> = installed(all)
        .into_iter()
        .filter(|c| selected.is_empty() || selected.iter().any(|id| id == c.id))
        .collect();
    if found.is_empty() && !enable_warp {
        eprintln!("No supported agent found. See docs/mcp.md to register manually.");
        return Ok(1);
    }
    // Agents named with --client, or --yes, need no question; otherwise ask
    // which agents, then about the skill.
    let interactive = !yes && selected.is_empty();
    let menus = {
        use std::io::IsTerminal;
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
    };
    let verb = if remove {
        "Remove torrentx from"
    } else {
        "Set up torrentx in"
    };
    let chosen: Vec<_> = if !interactive || found.is_empty() {
        found
    } else if menus {
        let names: Vec<_> = found.iter().map(|c| c.name).collect();
        let Some(picked) = check(verb, &names)? else {
            eprintln!("Cancelled; nothing changed.");
            return Ok(1);
        };
        found
            .into_iter()
            .enumerate()
            .filter(|(i, _)| picked.contains(i))
            .map(|(_, c)| c)
            .collect()
    } else {
        let mut chosen = Vec::new();
        for client in found {
            if ask(&format!("{verb} {}?", client.name), true)? {
                chosen.push(client);
            }
        }
        chosen
    };
    if chosen.is_empty() && !enable_warp {
        eprintln!("No agent chosen; nothing changed.");
        return Ok(0);
    }
    const SKILL: &str =
        "Also install the torrentx skill (how to search, inspect and report) for these agents?";
    let skill = !chosen.is_empty()
        && !remove
        && !no_skill
        && (yes
            || if menus {
                match pick(SKILL, &["Yes", "No"])? {
                    Some(answer) => answer == 0,
                    None => {
                        eprintln!("Cancelled; nothing changed.");
                        return Ok(1);
                    }
                }
            } else {
                ask(SKILL, true)?
            });
    let changes = plan(&chosen, &exe, remove, skill);
    if !changes.is_empty() {
        eprintln!("torrentx MCP server: {} mcp", exe.display());
        for change in &changes {
            eprintln!("  {change}");
        }
    }
    let change_agents = changes
        .iter()
        .any(|c| !matches!(c, Change::Unchanged { .. }));
    if !change_agents && warp.is_none() {
        eprintln!("Nothing to change.");
        return Ok(0);
    }
    let apply_now = !change_agents || yes
        || if menus {
            pick("Apply these changes?", &["Apply", "Cancel"])? == Some(0)
        } else {
            ask("Apply these changes?", true)?
        };
    if !apply_now {
        eprintln!("Nothing changed.");
        return Ok(1);
    }
    let approve_warp = if warp.as_ref().is_some_and(WarpSetup::needs_registration) {
        if accept_warp_terms {
            true
        } else {
            let prompt = format!("Enable WARP for search and accept Cloudflare's terms ({TERMS_URL})?");
            if menus {
                use dialoguer::{Confirm, theme::ColorfulTheme};
                Confirm::with_theme(&ColorfulTheme::default())
                    .with_prompt(prompt)
                    .default(false)
                    .interact_opt()
                    .map_err(std::io::Error::from)?
                    .unwrap_or(false)
            } else {
                ask(&prompt, false)?
            }
        }
    } else {
        false
    };
    let mut failed = false;
    if change_agents {
        for change in &changes {
            match apply(change) {
                Ok(done) => eprintln!("  {done}"),
                Err(error) => {
                    failed = true;
                    eprintln!("  {error}");
                }
            }
        }
    }
    let mut warp_ready = false;
    if let Some(warp) = warp {
        if approve_warp || !warp.needs_registration() {
            eprintln!("Checking WARP through wireproxy...");
            match Box::pin(warp.enable(approve_warp)).await {
                Ok(()) => {
                    warp_ready = true;
                    eprintln!("WARP verified. Search profile saved at {}", warp.profile().display());
                }
                Err(error) => {
                    failed = true;
                    eprintln!("WARP setup failed. {error}");
                }
            }
        } else {
            eprintln!("WARP setup skipped.");
        }
    }
    if change_agents || warp_ready {
        eprintln!("Restart any running agents to load the change.");
    }
    Ok(u8::from(failed))
}

/// Everything that decides how a request runs. `agent` forwards to a daemon
/// only when the daemon was started with exactly the same values.
fn daemon_configuration(
    assets: &Path,
    python: &Path,
    ffprobe: &Path,
    runtime: &torrent_search::torrent::TorrentRuntime,
    backend: SourceBackend,
    lime_override: Option<LimeTorrentsBackend>,
) -> serde_json::Value {
    serde_json::json!({
        "assets": assets,
        "python": python,
        "ffprobe": ffprobe,
        "rqbit": runtime.rqbit,
        "torrent_cache": runtime.cache_directory,
        "download_limit_bytes_per_second": runtime.download_limit_bytes_per_second,
        "source_backend": format!("{backend:?}"),
        "limetorrents_backend": lime_override.map(|value| match value {
            LimeTorrentsBackend::Python => "python",
            LimeTorrentsBackend::Rust => "rust",
        }),
    })
}

async fn daemon_command(command: DaemonCommand) -> Result<u8, SearchError> {
    use torrent_search::daemon::{DaemonClient, discovery_path, read_discovery};
    let path = discovery_path();
    let Some(client) = DaemonClient::discover(&path).await else {
        eprintln!("No daemon is running");
        return Ok(1);
    };
    match command {
        DaemonCommand::Status => {
            println!("{}", serde_json::to_string_pretty(&client.health().await?)?);
            Ok(0)
        }
        DaemonCommand::Stop => {
            client.shutdown().await?;
            // The daemon removes its discovery file as the last step of stopping.
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            while read_discovery(&path).is_some_and(|info| info.token == client.info().token) {
                if std::time::Instant::now() >= deadline {
                    eprintln!("The daemon did not stop within 60 s");
                    return Ok(1);
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            eprintln!("Daemon stopped");
            Ok(0)
        }
    }
}

/// Run the request in a daemon started with `configuration`. None when no
/// such daemon answers; the caller then runs it in this process.
async fn forward_agent(
    request: Vec<u8>,
    configuration: &serde_json::Value,
    format: ReportFormat,
    output: Option<&Path>,
    cancellation: &CancellationToken,
) -> Option<u8> {
    use torrent_search::daemon::{DaemonClient, discovery_path};
    let client = DaemonClient::discover(&discovery_path()).await?;
    if client.info().configuration != *configuration
        || client.info().version != env!("CARGO_PKG_VERSION")
    {
        return None;
    }
    // Dropping the forwarded request closes the connection; the daemon cancels it.
    let reply = tokio::select! {
        reply = client.agent(request) => reply,
        _ = cancellation.cancelled() => {
            eprintln!("Cancelled");
            return Some(130);
        }
    };
    let parsed = reply.and_then(|body| {
        let value: serde_json::Value = serde_json::from_slice(&body)?;
        Ok((body, value))
    });
    let (body, value) = match parsed {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("{error}; running in this process");
            return None;
        }
    };
    let rendered = match format {
        ReportFormat::Json => Ok(String::from_utf8_lossy(&body).into_owned()),
        ReportFormat::Markdown => torrent_search::markdown::render(&value),
    };
    if let Err(error) = rendered.and_then(|rendered| write_report(&rendered, output)) {
        eprintln!("Cannot write report: {error}");
        return Some(1);
    }
    Some(torrent_search::daemon::exit_code(&value))
}

fn configured_sources(
    assets: &Path,
    python: &Path,
    backend: SourceBackend,
    lime_override: Option<LimeTorrentsBackend>,
) -> Result<Vec<Arc<dyn torrent_search::SearchSource>>, SearchError> {
    let sources = load_sources(assets, python)?;
    let lime_override = lime_override.map(|value| match value {
        LimeTorrentsBackend::Python => SourceBackend::Python,
        LimeTorrentsBackend::Rust => SourceBackend::Rust,
    });
    torrent_search::sources::native::configure(sources, assets, backend, lime_override)
}

#[allow(clippy::too_many_arguments)] // CLI options passed through unchanged.
async fn execute_agent(
    path: Option<&Path>,
    assets: &Path,
    python: &Path,
    backend: SourceBackend,
    lime_override: Option<LimeTorrentsBackend>,
    ffprobe: &Path,
    torrent_runtime: &torrent_search::torrent::TorrentRuntime,
    daemon: Option<&serde_json::Value>,
    format: ReportFormat,
    output: Option<&Path>,
) -> u8 {
    use torrent_search::agent::{AgentRequest, AgentResponse};
    let started = std::time::Instant::now();
    let read_request = || -> Result<(Vec<u8>, AgentRequest), SearchError> {
        let bytes = read_report(path)?;
        let request: AgentRequest = serde_json::from_slice(&bytes)?;
        request.validate()?;
        Ok((bytes, request))
    };
    let cancellation = CancellationToken::new();
    let signal = cancellation.clone();
    let interrupt = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    let parsed = read_request();
    if let (Ok((bytes, _)), Some(configuration)) = (&parsed, daemon)
        && let Some(code) =
            forward_agent(bytes.clone(), configuration, format, output, &cancellation).await
    {
        interrupt.abort();
        return code;
    }
    let mut response = match parsed.map(|(_, request)| request) {
        Err(error) => AgentResponse::failure(error),
        Ok(request) => {
            let sources = if request.requires_sources() {
                configured_sources(assets, python, backend, lime_override)
            } else {
                Ok(vec![])
            };
            match sources {
                Err(error) => AgentResponse::failure(error),
                Ok(sources) => {
                    torrent_search::agent::execute_with_runtime(
                        request,
                        sources,
                        cancellation,
                        ffprobe,
                        torrent_runtime,
                    )
                    .await
                }
            }
        }
    };
    interrupt.abort();
    response.elapsed_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    let rendered = match format {
        ReportFormat::Json => serde_json::to_string(&response).map_err(SearchError::from),
        ReportFormat::Markdown => serde_json::to_value(&response)
            .map_err(SearchError::from)
            .and_then(|value| torrent_search::markdown::render(&value)),
    };
    if let Err(error) = rendered.and_then(|rendered| write_report(&rendered, output)) {
        eprintln!("Cannot write report: {error}");
        return 1;
    }
    response.exit_code()
}

fn read_report(path: Option<&Path>) -> Result<Vec<u8>, SearchError> {
    let reader: Box<dyn Read> = match path {
        Some(path) => Box::new(std::fs::File::open(path)?),
        None => Box::new(std::io::stdin()),
    };
    let mut bytes = Vec::new();
    reader
        .take(torrent_search::agent::MAX_REQUEST_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > torrent_search::agent::MAX_REQUEST_BYTES {
        return Err(SearchError::InvalidRequest(
            "Report/request exceeds 16 MiB".into(),
        ));
    }
    if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
        bytes.drain(..3);
    }
    Ok(bytes)
}

fn write_report(report: &str, path: Option<&Path>) -> Result<(), SearchError> {
    match path {
        Some(path) => {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)?;
            file.write_all(report.as_bytes())?;
            file.write_all(b"\n")?;
        }
        None => println!("{report}"),
    }
    Ok(())
}
