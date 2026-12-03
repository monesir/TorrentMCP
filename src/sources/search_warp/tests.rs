use super::*;
use std::{net::UdpSocket, path::Path};
use tokio::{net::TcpListener, task::JoinHandle};

async fn request_line(socket: &mut TcpStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        assert!(head.len() < 8192);
        head.push(socket.read_u8().await.unwrap());
    }
    String::from_utf8(head).unwrap()
}

async fn listen() -> TcpListener {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
}

async fn ready_http() -> (std::net::SocketAddr, JoinHandle<()>) {
    let listener = listen().await;
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        assert!(request_line(&mut socket).await.starts_with("GET "));
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ntunnel")
            .await
            .unwrap();
    });
    (address, server)
}

#[tokio::test]
async fn retries_a_qualified_public_search_and_keeps_resolution_and_other_origins_direct() {
    let direct_server = listen().await;
    let direct_address = direct_server.local_addr().unwrap();
    let direct_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = direct_calls.clone();
    let direct_task = tokio::spawn(async move {
        loop {
            let (mut socket, _) = direct_server.accept().await.unwrap();
            let header = request_line(&mut socket).await;
            let path = header
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            record.lock().unwrap().push(path.to_owned());
            let (status, extra, body) = match path {
                "/challenge" => (
                    "403 Forbidden",
                    "cf-mitigated: challenge\r\n",
                    "blocked in your country",
                ),
                "/protected" => ("403 Forbidden", "", "sign in"),
                "/throttled" => ("429 Too Many Requests", "", "rate limited"),
                "/geo" => (
                    "403 Forbidden",
                    "",
                    "This catalog is not available in your country",
                ),
                "/healthy" => ("200 OK", "", "direct"),
                _ => ("451 Unavailable For Legal Reasons", "", "blocked"),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let fake_socks = listen().await;
    let socks_address = fake_socks.local_addr().unwrap();
    let proxy_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = proxy_calls.clone();
    let proxy_task = tokio::spawn(async move {
        loop {
            let (mut socket, _) = fake_socks.accept().await.unwrap();
            let mut greeting = [0; 2];
            socket.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting[0], 5);
            let mut methods = vec![0; greeting[1].into()];
            socket.read_exact(&mut methods).await.unwrap();
            assert!(methods.contains(&0));
            socket.write_all(&[5, 0]).await.unwrap();
            let mut command = [0; 5];
            socket.read_exact(&mut command).await.unwrap();
            assert_eq!(&command[..4], &[5, 1, 0, 3]);
            let mut host = vec![0; command[4].into()];
            socket.read_exact(&mut host).await.unwrap();
            assert_eq!(host, b"search.example.test");
            assert_eq!(socket.read_u16().await.unwrap(), direct_address.port());
            socket
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();
            let header = request_line(&mut socket).await;
            let path = header
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            record.lock().unwrap().push(path.to_owned());
            let response: &[u8] = if path == "/redirect" {
                b"HTTP/1.1 302 Found\r\nLocation: /redirected.torrent\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nproxy"
            };
            socket.write_all(response).await.unwrap();
        }
    });
    let origin = format!("http://search.example.test:{}", direct_address.port());
    let direct = Client::builder()
        .no_proxy()
        .resolve("search.example.test", direct_address)
        .resolve("other.example.test", direct_address)
        .build()
        .unwrap();
    let warp = Arc::new(SearchWarp {
        executable: PathBuf::new(),
        profile: PathBuf::new(),
        state: Mutex::default(),
        test_client: make_proxy_client(&format!("socks5h://{socks_address}")),
    });
    let fresh = || SearchScope::for_source(Some(warp.clone()), &origin);
    let search = |path| SearchScope::send(&direct, direct.get(format!("{origin}{path}")));

    for (path, expected) in [
        ("/challenge", 403),
        ("/protected", 403),
        ("/throttled", 429),
        ("/healthy", 200),
    ] {
        let scope = fresh();
        assert_eq!(
            scope.run(search(path)).await.unwrap().status().as_u16(),
            expected
        );
        assert!(!scope.used_warp());
    }
    assert!(proxy_calls.lock().unwrap().is_empty());

    let scope = fresh();
    assert_eq!(
        scope
            .run(search("/geo"))
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "proxy"
    );
    assert!(scope.used_warp());
    // Further catalog pages for the same source can use the working route.
    assert_eq!(
        scope
            .run(search("/page/2"))
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "proxy"
    );
    // Download path and distinct origin stay direct even inside a search.
    assert_eq!(
        scope
            .run(search("/file.torrent"))
            .await
            .unwrap()
            .status()
            .as_u16(),
        451
    );
    let other = format!("http://other.example.test:{}/other", direct_address.port());
    assert_eq!(
        scope
            .run(SearchScope::send(&direct, direct.get(other)))
            .await
            .unwrap()
            .status()
            .as_u16(),
        451
    );
    // A later resolver uses the same HTTP helper but never enters the scope.
    assert_eq!(search("/identity").await.unwrap().status().as_u16(), 451);
    let legal = fresh();
    assert_eq!(
        legal
            .run(search("/legal"))
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "proxy"
    );
    let redirect = fresh();
    assert_eq!(
        redirect
            .run(search("/redirect"))
            .await
            .unwrap()
            .status()
            .as_u16(),
        451
    );
    assert!(!redirect.used_warp());
    assert_eq!(
        *proxy_calls.lock().unwrap(),
        ["/geo", "/page/2", "/legal", "/redirect"]
    );
    assert!(
        direct_calls
            .lock()
            .unwrap()
            .iter()
            .all(|path| path != "/page/2")
    );
    direct_task.abort();
    proxy_task.abort();
}

fn stock_wireproxy() -> PathBuf {
    std::env::var_os("TORRENTX_TEST_WIREPROXY")
        .map(PathBuf::from)
        .expect("Set TORRENTX_TEST_WIREPROXY to the staged wireproxy executable")
}

fn spawn_wireproxy(executable: &Path, profile: &Path) -> Child {
    let mut command = Command::new(executable);
    command
        .arg("-c")
        .arg(profile)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    command.spawn().unwrap()
}

#[tokio::test]
#[ignore = "requires the pinned wireproxy executable; uses a loopback WireGuard peer"]
async fn stock_wireproxy_transports_http_to_a_real_wireguard_peer_and_stops() {
    let executable = stock_wireproxy();
    let temp = tempfile::tempdir().unwrap();
    let alice = temp.path().join("alice profile.conf");
    let bob = temp.path().join("bob.conf");
    let (origin, http) = ready_http().await;
    let reservation = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = reservation.local_addr().unwrap().port();
    // RFC 7748 X25519 test keys. These peers are isolated to the fixture.
    std::fs::write(&alice, format!("[Interface]\nAddress = 10.73.0.1/32\nPrivateKey = dwdtCnMYpX08FsFyUbJmRd9ML4frwJkqsXf7pR25LCo=\n\n[Peer]\nPublicKey = 3p7bfXt9wbTTW2HC7OQ1Nz+DQ8hbeGdNrfx+FG+IK08=\nEndpoint = 127.0.0.1:{port}\nAllowedIPs = 10.73.0.2/32\n")).unwrap();
    std::fs::write(&bob, format!("[Interface]\nAddress = 10.73.0.2/32\nListenPort = {port}\nPrivateKey = XasIfmJKikt54X+Lg4AO5m87sSkmGLb9HC+LJ/+I4Os=\n\n[Peer]\nPublicKey = hSDwCYkwp1R0i33ctD73Wg2/Og0mOBr066SpjqqbTmo=\nAllowedIPs = 10.73.0.1/32\n\n[TCPServerTunnel]\nListenPort = 8080\nTarget = {origin}\n")).unwrap();
    drop(reservation);
    let mut bob = spawn_wireproxy(&executable, &bob);
    let manager = Arc::new(SearchWarp {
        executable,
        profile: alice,
        state: Mutex::default(),
        test_client: None,
    });
    let gate = listen().await;
    let gate_addr = gate.local_addr().unwrap();
    let blocked = tokio::spawn(async move {
        let (mut socket, _) = gate.accept().await.unwrap();
        assert!(request_line(&mut socket).await.starts_with("GET "));
        socket.write_all(b"HTTP/1.1 451 Unavailable For Legal Reasons\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
    });
    // A test-only direct proxy returns 451 instead of requiring a real blocked
    // site. The replay itself travels through the two real WireGuard peers.
    let direct = Client::builder()
        .no_proxy()
        .proxy(reqwest::Proxy::all(format!("http://{gate_addr}")).unwrap())
        .timeout(RETRY_TIMEOUT)
        .build()
        .unwrap();
    let target = Url::parse("http://10.73.0.2:8080/probe").unwrap();
    let scope = SearchScope(Some(Arc::new(SearchRoute {
        origin: target.origin(),
        warp: manager.clone(),
        attempted: AtomicBool::new(false),
        used: AtomicBool::new(false),
    })));
    assert!(manager.state.lock().await.running.is_none());
    let response = scope
        .run(SearchScope::send(&direct, direct.get(target)))
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), "tunnel");
    assert!(scope.used_warp());
    blocked.await.unwrap();
    http.await.unwrap();
    let running = manager.state.lock().await;
    let directory = running
        .running
        .as_ref()
        .unwrap()
        ._directory
        .path()
        .to_owned();
    let config = std::fs::read_to_string(directory.join("wireproxy.conf")).unwrap();
    assert!(config.contains("BindAddress = 127.0.0.1:"));
    assert!(!config.contains("PrivateKey"));
    drop(running);

    let address = config
        .lines()
        .find_map(|line| line.strip_prefix("BindAddress = "))
        .unwrap();
    drop(scope);
    drop(manager);
    tokio::time::timeout(Duration::from_secs(3), async {
        while TcpStream::connect(address).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("wireproxy listener still alive");
    assert!(!directory.exists());
    bob.kill().await.unwrap();
}
