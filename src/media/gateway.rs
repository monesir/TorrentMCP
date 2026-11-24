use super::MediaInput;
use crate::SearchError;
use std::{
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

const READ_CHUNK: u64 = 256 * 1024;

enum ByteSource {
    File(PathBuf),
    Http {
        client: reqwest::Client,
        url: String,
    },
}

#[derive(Default)]
pub struct ReadState {
    pub bytes_read: AtomicU64,
    pub requests: AtomicU64,
    pub failure: Mutex<Option<String>>,
}

impl ReadState {
    fn reserve(&self, count: u64, budget: u64) -> bool {
        if self
            .bytes_read
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(count).filter(|next| *next <= budget)
            })
            .is_err()
        {
            self.failure
                .lock()
                .unwrap()
                .get_or_insert("read_budget_exceeded".into());
            return false;
        }
        self.requests.fetch_add(1, Ordering::Relaxed);
        true
    }
}

pub struct ReadGateway {
    pub url: String,
    pub size: u64,
    pub state: Arc<ReadState>,
    local_reader: Option<Arc<Mutex<std::fs::File>>>,
    budget: u64,
    shutdown: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl ReadGateway {
    pub async fn start(input: &MediaInput, budget: u64) -> Result<Self, SearchError> {
        let mut initial_bytes = 0;
        let (source, size) = match input {
            MediaInput::LocalFile { path } => {
                let path = path.canonicalize()?;
                let metadata = tokio::fs::metadata(&path).await?;
                if !metadata.is_file() || metadata.len() == 0 {
                    return Err(SearchError::InvalidRequest(
                        "Media input must be a nonempty regular file".into(),
                    ));
                }
                (ByteSource::File(path), metadata.len())
            }
            MediaInput::DownloadService { url, size_bytes } => {
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map_err(|error| SearchError::Runtime(error.to_string()))?;
                (
                    ByteSource::Http {
                        client,
                        url: url.clone(),
                    },
                    *size_bytes,
                )
            }
            MediaInput::RemoteHttps { url, size_bytes } => {
                super::remote::validate(url, *size_bytes)?;
                let client = super::remote::client()?;
                let size = match size_bytes {
                    Some(size) => *size,
                    None => {
                        initial_bytes = 1;
                        remote_size(&client, url).await?
                    }
                };
                (
                    ByteSource::Http {
                        client,
                        url: url.clone(),
                    },
                    size,
                )
            }
        };
        let local_reader = match &source {
            ByteSource::File(path) => Some(Arc::new(Mutex::new(std::fs::File::open(path)?))),
            ByteSource::Http { .. } => None,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/media", listener.local_addr()?);
        let state = Arc::new(ReadState::default());
        state.bytes_read.store(initial_bytes, Ordering::Relaxed);
        state.requests.store(initial_bytes, Ordering::Relaxed);
        let task_state = state.clone();
        let shutdown = CancellationToken::new();
        let stop = shutdown.clone();
        let task = tokio::spawn(async move {
            loop {
                let work = async {
                    let (mut socket, _) = listener.accept().await?;
                    serve(&mut socket, &source, size, budget, &task_state).await
                };
                tokio::select! {
                    _ = stop.cancelled() => break,
                    result = work => if let Err(error) = result {
                        // Client disconnects during seeks are normal, source failures are recorded separately.
                        if error.kind() != io::ErrorKind::BrokenPipe && error.kind() != io::ErrorKind::ConnectionReset {
                            let mut failure = task_state.failure.lock().unwrap();
                            failure.get_or_insert_with(|| error.to_string());
                        }
                    }
                }
            }
        });
        Ok(Self {
            url,
            size,
            state,
            local_reader,
            budget,
            shutdown,
            task: Some(task),
        })
    }

    /// Native EBML readers can seek a local file without hundreds of loopback
    /// HTTP connections. Remote inputs still use the strict range gateway.
    /// Charge exactly the same shared budget before any I/O, including failures.
    pub(crate) async fn local_range(
        &self,
        start: u64,
        length: usize,
    ) -> Option<Result<Vec<u8>, SearchError>> {
        let file = self.local_reader.as_ref()?.clone();
        if length == 0 {
            return Some(Ok(Vec::new()));
        }
        if length as u64 > READ_CHUNK
            || start
                .checked_add(length as u64)
                .is_none_or(|end| end > self.size)
        {
            return Some(Err(SearchError::Runtime("reference_read_failed".into())));
        }
        if !self.state.reserve(length as u64, self.budget) {
            return Some(Err(SearchError::Runtime("read_budget_exceeded".into())));
        }
        let result = tokio::task::spawn_blocking(move || {
            use std::io::{Read, Seek};
            let mut file = file
                .lock()
                .map_err(|_| io::Error::other("Local reader unavailable"))?;
            file.seek(io::SeekFrom::Start(start))?;
            let mut bytes = vec![0; length];
            file.read_exact(&mut bytes)?;
            Ok::<_, io::Error>(bytes)
        })
        .await;
        Some(match result {
            Ok(Ok(bytes)) => Ok(bytes),
            _ => {
                self.state
                    .failure
                    .lock()
                    .unwrap()
                    .get_or_insert("source_read_failed".into());
                Err(SearchError::Runtime("reference_read_failed".into()))
            }
        })
    }

    pub async fn stop(mut self) {
        self.shutdown.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ReadGateway {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn serve(
    socket: &mut TcpStream,
    source: &ByteSource,
    size: u64,
    budget: u64,
    state: &ReadState,
) -> io::Result<()> {
    let mut header = Vec::new();
    // Read only the header. No request body, persistent connection or pipelining is supported.
    while !header.ends_with(b"\r\n\r\n") {
        if header.len() >= 8192 {
            return reply(socket, 400, "Bad Request").await;
        }
        header.push(socket.read_u8().await?);
    }
    let text = String::from_utf8_lossy(&header);
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("");
    let parts: Vec<_> = first.split_whitespace().collect();
    if parts.len() != 3 || parts[1] != "/media" || !["GET", "HEAD"].contains(&parts[0]) {
        return reply(socket, 404, "Not Found").await;
    }
    if parts[0] == "HEAD" {
        return socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n").as_bytes()).await;
    }
    let range = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.eq_ignore_ascii_case("range"))
        .map(|(_, value)| value.trim());
    let (start, requested_end) = match range {
        Some(value) => {
            let Some((start, end)) = value
                .strip_prefix("bytes=")
                .and_then(|value| value.split_once('-'))
            else {
                return reply(socket, 416, "Range Not Satisfiable").await;
            };
            let Ok(start) = start.parse::<u64>() else {
                return reply(socket, 416, "Range Not Satisfiable").await;
            };
            let end = if end.is_empty() {
                size - 1
            } else {
                match end.parse::<u64>() {
                    Ok(end) => end,
                    Err(_) => return reply(socket, 416, "Range Not Satisfiable").await,
                }
            };
            (start, end)
        }
        None => (0, size - 1),
    };
    if start >= size || requested_end < start {
        return reply(socket, 416, "Range Not Satisfiable").await;
    }
    let remaining = budget.saturating_sub(state.bytes_read.load(Ordering::Relaxed));
    if remaining == 0 {
        state
            .failure
            .lock()
            .unwrap()
            .get_or_insert("read_budget_exceeded".into());
        return reply(socket, 503, "Read Budget Exceeded").await;
    }
    let end = requested_end
        .min(size - 1)
        .min(start.saturating_add(READ_CHUNK.min(remaining)) - 1);
    let count = end - start + 1;
    // Reserve the full range before I/O: even a failed read consumes budget.
    if !state.reserve(count, budget) {
        return reply(socket, 503, "Read Budget Exceeded").await;
    }
    let begun = std::time::Instant::now();
    let read = read_range(source, start, end, size).await;
    if std::env::var_os("TORRENT_SEARCH_TRACE_READS").is_some() {
        eprintln!("read {start} +{count} {} ms", begun.elapsed().as_millis());
    }
    let data = match read {
        Ok(data) => data,
        Err(error) => {
            state
                .failure
                .lock()
                .unwrap()
                .get_or_insert_with(|| format!("source_read_failed: {error}"));
            return reply(socket, 502, "Source Read Failed").await;
        }
    };
    socket.write_all(format!("HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\nContent-Length: {count}\r\nContent-Range: bytes {start}-{end}/{size}\r\nConnection: close\r\n\r\n").as_bytes()).await?;
    socket.write_all(&data).await
}

async fn read_range(source: &ByteSource, start: u64, end: u64, size: u64) -> io::Result<Vec<u8>> {
    let count = (end - start + 1) as usize;
    match source {
        ByteSource::File(path) => {
            let mut file = tokio::fs::File::open(path).await?;
            file.seek(io::SeekFrom::Start(start)).await?;
            let mut data = vec![0; count];
            file.read_exact(&mut data).await?;
            Ok(data)
        }
        ByteSource::Http { client, url } => {
            let mut response = client
                .get(url)
                .header("Range", format!("bytes={start}-{end}"))
                .header("Accept-Encoding", "identity")
                .send()
                .await
                .map_err(|_| io::Error::other("Media range request failed"))?;
            let expected = format!("bytes {start}-{end}/{size}");
            if response.status() != 206
                || response
                    .headers()
                    .get("content-range")
                    .and_then(|value| value.to_str().ok())
                    != Some(expected.as_str())
                || response.content_length() != Some(count as u64)
                || !uncompressed(response.headers())
            {
                return Err(io::Error::other(
                    "Downloader must return exact uncompressed 206 ranges with Content-Length and stable total size",
                ));
            }
            let mut data = Vec::with_capacity(count);
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| io::Error::other("Media range body failed"))?
            {
                if data.len() + chunk.len() > count {
                    return Err(io::Error::other("Range body exceeds requested size"));
                }
                data.extend_from_slice(&chunk);
            }
            if data.len() != count {
                return Err(io::Error::other("Incomplete range body"));
            }
            Ok(data)
        }
    }
}

fn uncompressed(headers: &reqwest::header::HeaderMap) -> bool {
    // identity explicitly means no transformation; cloud CDNs may send it.
    headers.get_all("content-encoding").iter().all(|value| {
        value
            .to_str()
            .is_ok_and(|value| value.trim().eq_ignore_ascii_case("identity"))
    })
}

async fn remote_size(client: &reqwest::Client, url: &str) -> Result<u64, SearchError> {
    let invalid = || {
        SearchError::Runtime(
            "Remote media must provide exact uncompressed 206 ranges with a stable total size"
                .into(),
        )
    };
    let mut response = client
        .get(url)
        .header("Range", "bytes=0-0")
        .header("Accept-Encoding", "identity")
        .send()
        .await
        .map_err(|_| invalid())?;
    let size = response
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes 0-0/"))
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0 && *v <= 16 * 1024u64.pow(4))
        .ok_or_else(invalid)?;
    if response.status() != 206
        || response.content_length() != Some(1)
        || !uncompressed(response.headers())
    {
        return Err(invalid());
    }
    let mut received = 0;
    while let Some(chunk) = response.chunk().await.map_err(|_| invalid())? {
        received += chunk.len();
        if received > 1 {
            return Err(invalid());
        }
    }
    if received != 1 {
        return Err(invalid());
    }
    Ok(size)
}

async fn reply(socket: &mut TcpStream, code: u16, reason: &str) -> io::Result<()> {
    socket
        .write_all(
            format!("HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_local_reads_share_exact_budget_with_http_and_stop_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("local.bin");
        std::fs::write(&path, b"0123456789abcdef").unwrap();
        let gateway = ReadGateway::start(&MediaInput::LocalFile { path }, 8)
            .await
            .unwrap();
        let address = gateway
            .url
            .strip_prefix("http://")
            .unwrap()
            .strip_suffix("/media")
            .unwrap()
            .to_owned();
        assert_eq!(gateway.local_range(2, 4).await.unwrap().unwrap(), b"2345");
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(&gateway.url)
            .header("Range", "bytes=8-11")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 206);
        assert_eq!(&response.bytes().await.unwrap()[..], b"89ab");
        assert_eq!(gateway.state.bytes_read.load(Ordering::Relaxed), 8);
        assert_eq!(gateway.state.requests.load(Ordering::Relaxed), 2);
        assert!(gateway.local_range(0, 1).await.unwrap().is_err());
        assert_eq!(gateway.state.bytes_read.load(Ordering::Relaxed), 8);
        assert_eq!(
            gateway.state.failure.lock().unwrap().as_deref(),
            Some("read_budget_exceeded")
        );
        gateway.stop().await;
        assert!(TcpStream::connect(address).await.is_err());
    }

    #[tokio::test]
    async fn failed_local_read_consumes_budget_and_http_sources_cannot_take_local_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("truncated.bin");
        std::fs::write(&path, b"01234567").unwrap();
        let gateway = ReadGateway::start(&MediaInput::LocalFile { path: path.clone() }, 8)
            .await
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(2)
            .unwrap();
        assert!(gateway.local_range(0, 8).await.unwrap().is_err());
        assert_eq!(gateway.state.bytes_read.load(Ordering::Relaxed), 8);
        assert_eq!(
            gateway.state.failure.lock().unwrap().as_deref(),
            Some("source_read_failed")
        );
        gateway.stop().await;
        let remote = ReadGateway::start(
            &MediaInput::DownloadService {
                url: "http://127.0.0.1:1/not-opened".into(),
                size_bytes: 8,
            },
            8,
        )
        .await
        .unwrap();
        assert!(remote.local_range(0, 1).await.is_none());
        assert_eq!(remote.state.bytes_read.load(Ordering::Relaxed), 0);
        remote.stop().await;
    }

    #[tokio::test]
    async fn size_discovery_requires_a_single_exact_uncompressed_range() {
        for (status, content_range, encoding, body, expected) in [
            ("206 Partial Content", "bytes 0-0/100", "", "x", Some(100)),
            (
                "206 Partial Content",
                "bytes 0-0/100",
                "Content-Encoding: identity\r\n",
                "x",
                Some(100),
            ),
            ("200 OK", "bytes 0-0/100", "", "x", None),
            ("206 Partial Content", "bytes 1-1/100", "", "x", None),
            ("206 Partial Content", "bytes 0-0/0", "", "x", None),
            (
                "206 Partial Content",
                "bytes 0-0/100",
                "Content-Encoding: gzip\r\n",
                "x",
                None,
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(socket.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap().to_lowercase();
                assert!(header.contains("range: bytes=0-0"));
                assert!(header.contains("accept-encoding: identity"));
                socket.write_all(format!("HTTP/1.1 {status}\r\nContent-Range: {content_range}\r\nContent-Length: 1\r\n{encoding}Connection: close\r\n\r\n{body}").as_bytes()).await.unwrap();
            });
            let client = reqwest::Client::builder()
                .no_proxy()
                .no_gzip()
                .build()
                .unwrap();
            let value =
                remote_size(&client, &format!("http://{address}/media?secret=hidden")).await;
            assert_eq!(value.ok(), expected);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn range_reader_accepts_identity_but_rejects_compression_and_wrong_lengths() {
        for (encoding, length, expected) in [
            ("", 4, true),
            ("Content-Encoding: identity\r\n", 4, true),
            ("Content-Encoding: Identity\r\n", 4, true),
            ("Content-Encoding: gzip\r\n", 4, false),
            ("Content-Encoding: br\r\n", 4, false),
            ("Content-Encoding: identity, gzip\r\n", 4, false),
            (
                "Content-Encoding: identity\r\nContent-Encoding: gzip\r\n",
                4,
                false,
            ),
            ("Content-Encoding: identity\r\n", 3, false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(socket.read_u8().await.unwrap());
                }
                socket.write_all(format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-5/100\r\nContent-Length: {length}\r\n{encoding}Connection: close\r\n\r\nabcd").as_bytes()).await.unwrap();
            });
            let source = ByteSource::Http {
                client: reqwest::Client::builder()
                    .no_proxy()
                    .no_gzip()
                    .build()
                    .unwrap(),
                url: format!("http://{address}/media"),
            };
            assert_eq!(
                read_range(&source, 2, 5, 100).await.is_ok(),
                expected,
                "{encoding}"
            );
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn dropping_gateway_closes_the_listener_even_if_caller_drops_its_future() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bytes.bin");
        std::fs::write(&path, [1u8; 64]).unwrap();
        let gateway = ReadGateway::start(&MediaInput::LocalFile { path }, 65536)
            .await
            .unwrap();
        let address = gateway
            .url
            .trim_start_matches("http://")
            .trim_end_matches("/media")
            .to_owned();
        drop(gateway);
        tokio::task::yield_now().await;
        assert!(TcpStream::connect(address).await.is_err());
    }
}
