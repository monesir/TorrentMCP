//! Lazy, search-scoped retry through a userspace WireGuard peer.
#[cfg(test)]
mod tests;
use reqwest::{Client, RequestBuilder, Response, StatusCode, redirect::Policy};
use std::{
    future::Future,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::{Child, Command},
    sync::Mutex,
    time::Instant,
};
use url::{Host, Origin, Url};

const START_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_TIMEOUT: Duration = Duration::from_secs(7);

pub(super) struct SearchWarp {
    executable: PathBuf,
    profile: PathBuf,
    state: Mutex<ProxyState>,
    #[cfg(test)]
    test_client: Option<Client>,
}

#[derive(Default)]
struct ProxyState {
    running: Option<RunningProxy>,
    retry_after: Option<Instant>,
}

struct RunningProxy {
    child: Child,
    client: Client,
    _directory: tempfile::TempDir,
}

struct SearchRoute {
    warp: Arc<SearchWarp>,
    origin: Origin,
    attempted: AtomicBool,
    used: AtomicBool,
}

// A scope is entered only by public index searches. Resolution, execution,
// and separately spawned tasks never inherit it.
tokio::task_local! {
    static SEARCH_ROUTE: Arc<SearchRoute>;
}

pub(super) struct SearchScope(Option<Arc<SearchRoute>>);

pub(crate) fn runtime_program(executable: &Path, name: &str) -> Option<PathBuf> {
    let file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.into()
    };
    Some(executable.parent()?.join("runtime/search").join(file))
}

pub(crate) fn profile_path() -> Option<PathBuf> {
    match std::env::var_os("TORRENTX_WARP_PROFILE") {
        Some(path) if path == "off" || path.is_empty() => None,
        Some(path) => Some(path.into()),
        None => Some(
            std::env::var_os("TORRENTX_CONFIG_DIR")
                .map(PathBuf::from)
                .or_else(|| std::env::home_dir().map(|home| home.join(".gemini/config")))?
                .join("torrentx-warp.conf"),
        ),
    }
}

impl SearchWarp {
    pub(super) fn bundled() -> Option<Arc<Self>> {
        let executable = runtime_program(&std::env::current_exe().ok()?, "wireproxy")?;
        Some(Arc::new(Self::new(executable, profile_path()?)))
    }

    fn new(executable: PathBuf, profile: PathBuf) -> Self {
        Self {
            executable,
            profile,
            state: Mutex::default(),
            #[cfg(test)]
            test_client: None,
        }
    }

    fn configured(&self) -> bool {
        #[cfg(test)]
        if self.test_client.is_some() {
            return true;
        }
        self.executable.is_file() && self.profile.is_file()
    }

    async fn client(&self) -> Option<Client> {
        #[cfg(test)]
        if let Some(client) = &self.test_client {
            return Some(client.clone());
        }
        let mut state = self.state.lock().await;
        if let Some(running) = &mut state.running
            && matches!(running.child.try_wait(), Ok(None))
        {
            return Some(running.client.clone());
        }
        state.running = None;
        if state.retry_after.is_some_and(|time| time > Instant::now()) {
            return None;
        }
        let started = tokio::time::timeout(START_TIMEOUT, self.start())
            .await
            .ok()
            .flatten();
        let Some(running) = started else {
            state.retry_after = Some(Instant::now() + Duration::from_secs(30));
            return None;
        };
        let client = running.client.clone();
        state.running = Some(running);
        state.retry_after = None;
        Some(client)
    }

    async fn start(&self) -> Option<RunningProxy> {
        if !self.configured() {
            return None;
        }
        let profile = std::path::absolute(&self.profile).ok()?;
        let profile = profile.to_str()?.replace('\\', "/");
        if profile.contains(['\r', '\n', '"']) {
            return None;
        }
        let directory = tempfile::Builder::new()
            .prefix("torrentx-warp-")
            .rand_bytes(32)
            .tempdir()
            .ok()?;
        let password = directory
            .path()
            .file_name()?
            .to_str()?
            .strip_prefix("torrentx-warp-")?;
        let reserved = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).ok()?;
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, reserved.local_addr().ok()?.port());
        let config = directory.path().join("wireproxy.conf");
        std::fs::write(&config, format!(
            "WGConfig = \"{profile}\"\n\n[Socks5]\nBindAddress = {address}\nUsername = torrentx\nPassword = {password}\n"
        )).ok()?;

        let mut command = Command::new(&self.executable);
        command
            .arg("-c")
            .arg(config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        drop(reserved);
        let mut child = command.spawn().ok()?;
        loop {
            if child.try_wait().ok()?.is_some() {
                return None;
            }
            if socks_ready(address).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let client = make_proxy_client(&format!("socks5h://torrentx:{password}@{address}"))?;
        Some(RunningProxy {
            child,
            client,
            _directory: directory,
        })
    }
}

pub(crate) async fn verify_live(executable: &Path, profile: &Path) -> Result<(), &'static str> {
    let mut tunnel = SearchWarp::new(executable.into(), profile.into());
    let client = tunnel
        .client()
        .await
        .ok_or("wireproxy could not start with this profile")?;
    let verified = verify_trace(&client).await;
    if let Some(mut running) = tunnel.state.get_mut().running.take() {
        running
            .child
            .kill()
            .await
            .map_err(|_| "wireproxy did not stop after verification")?;
    }
    verified
}

async fn verify_trace(client: &Client) -> Result<(), &'static str> {
    let mut response = client
        .get("https://www.cloudflare.com/cdn-cgi/trace")
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|_| "Could not reach Cloudflare through wireproxy")?;
    let mut trace = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Could not read Cloudflare's verification response")?
    {
        if trace.len() + chunk.len() > 16 * 1024 {
            return Err("Cloudflare's verification response exceeded 16 KiB");
        }
        trace.extend_from_slice(&chunk);
    }
    if String::from_utf8_lossy(&trace)
        .lines()
        .any(|line| matches!(line, "warp=on" | "warp=plus"))
    {
        Ok(())
    } else {
        Err("Cloudflare did not confirm that this connection uses WARP")
    }
}

async fn socks_ready(address: SocketAddrV4) -> bool {
    tokio::time::timeout(Duration::from_millis(120), async {
        let mut socket = TcpStream::connect(address).await?;
        socket.write_all(&[5, 1, 2]).await?;
        let mut reply = [0, 0];
        socket.read_exact(&mut reply).await?;
        Ok::<_, std::io::Error>(reply == [5, 2])
    })
    .await
    .is_ok_and(|result| result.unwrap_or(false))
}

fn make_proxy_client(address: &str) -> Option<Client> {
    Client::builder()
        .no_proxy()
        .proxy(reqwest::Proxy::all(address).ok()?)
        // Keep the retry on the same origin and retain magnet redirects.
        .redirect(Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                attempt.error("Too many search redirects")
            } else if is_catalogue_url(attempt.url())
                && attempt
                    .previous()
                    .first()
                    .is_some_and(|first| first.origin() == attempt.url().origin())
            {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .user_agent(super::native::browser_user_agent())
        .connect_timeout(Duration::from_secs(4))
        .timeout(RETRY_TIMEOUT)
        .build()
        .ok()
}

fn public_origin(site: &str) -> Option<Origin> {
    let url = Url::parse(site).ok()?;
    let Some(Host::Domain(domain)) = url.host() else {
        return None;
    };
    let domain = domain.trim_end_matches('.');
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || !domain.contains('.')
        || [".local", ".localhost", ".internal", ".lan", ".home.arpa"]
            .iter()
            .any(|suffix| domain.ends_with(suffix))
    {
        return None;
    }
    Some(url.origin())
}

fn is_catalogue_url(url: &Url) -> bool {
    let path = percent_encoding::percent_decode_str(url.path())
        .decode_utf8_lossy()
        .to_ascii_lowercase();
    !path.ends_with(".torrent")
        && !path.split('/').any(|segment| {
            matches!(
                segment,
                "download" | "download.php" | "gettorfile" | "get_torrent"
            )
        })
        && url.username().is_empty()
        && url.password().is_none()
}

impl SearchScope {
    pub(super) fn for_source(warp: Option<Arc<SearchWarp>>, site: &str) -> Self {
        let route = warp.zip(public_origin(site)).map(|(warp, origin)| {
            Arc::new(SearchRoute {
                warp,
                origin,
                attempted: AtomicBool::new(false),
                used: AtomicBool::new(false),
            })
        });
        Self(route)
    }

    pub(super) async fn run<T>(&self, search: impl Future<Output = T>) -> T {
        match &self.0 {
            Some(route) => SEARCH_ROUTE.scope(route.clone(), search).await,
            None => search.await,
        }
    }

    pub(super) fn used_warp(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|route| route.used.load(Ordering::Relaxed))
    }

    pub(super) async fn send(
        direct: &Client,
        request: RequestBuilder,
    ) -> reqwest::Result<Response> {
        let request = request.build()?;
        let Some(route) = SEARCH_ROUTE.try_with(Arc::clone).ok().filter(|route| {
            route.origin == request.url().origin()
                && is_catalogue_url(request.url())
                && !request
                    .headers()
                    .contains_key(reqwest::header::AUTHORIZATION)
                && !request.headers().contains_key(reqwest::header::COOKIE)
        }) else {
            return direct.execute(request).await;
        };

        if route.used.load(Ordering::Relaxed)
            && let Some(client) = route.warp.client().await
        {
            return client.execute(request).await;
        }
        let replay = request.try_clone();
        let mut initial = direct.execute(request).await;
        if let Some(request) = replay
            && !route.attempted.load(Ordering::Relaxed)
            && looks_blocked(&mut initial, &route).await
            && !route.attempted.swap(true, Ordering::Relaxed)
            && let Some(client) = route.warp.client().await
            && let Ok(retried) = client.execute(request).await
            && (retried.status().is_success()
                || retried
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .is_some_and(|location| location.as_bytes().starts_with(b"magnet:")))
            && !is_challenge(&retried)
            && !retried
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .is_some_and(|value| value.as_bytes().starts_with(b"application/x-bittorrent"))
        {
            route.used.store(true, Ordering::Relaxed);
            return Ok(retried);
        }
        initial
    }
}

pub(super) fn is_challenge(response: &Response) -> bool {
    response
        .headers()
        .get("cf-mitigated")
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"challenge"))
}

async fn looks_blocked(result: &mut reqwest::Result<Response>, route: &SearchRoute) -> bool {
    let origin = &route.origin;
    match result {
        Ok(response) if response.url().origin() == *origin && !is_challenge(response) => {
            if response.status() == StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS {
                return true;
            }
            if response.status() != StatusCode::FORBIDDEN
                || response
                    .headers()
                    .contains_key(reqwest::header::WWW_AUTHENTICATE)
            {
                return false;
            }
            if !route.warp.configured() {
                return false;
            }
            let Ok(Some(body)) = response.chunk().await else {
                return false;
            };
            let text = String::from_utf8_lossy(&body[..body.len().min(8192)]).to_ascii_lowercase();
            [
                "not available in your country",
                "not available in your region",
                "unavailable in your country",
                "blocked in your country",
                "your ip address has been blocked",
                "your ip address is blocked",
                "blocked by your isp",
                "geo-blocked",
                "geoblocked",
            ]
            .iter()
            .any(|marker| text.contains(marker))
        }
        Err(error) if error.url().is_some_and(|url| url.origin() == *origin) => {
            let mut cause = std::error::Error::source(error);
            while let Some(error) = cause {
                if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::NetworkUnreachable
                    )
                }) {
                    return true;
                }
                cause = error.source();
            }
            false
        }
        _ => false,
    }
}
