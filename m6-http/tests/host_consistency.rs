//! One client authority, one `Host` at the backend, on every ingress protocol.
//!
//! A request names its origin in the protocol's own way: `Host` on HTTP/1.1,
//! `:authority` on HTTP/2 and HTTP/3. The backend leg speaks `Host`, so the
//! edge must present the client's authority as `Host` whatever protocol it
//! arrived over.
//!
//! The HTTP/3 ingress copied the HTTP/2 forwarding header list but not the one
//! step that fills `Host` from `:authority`. A request that carried only
//! `:authority` and no `Host` was therefore forwarded with a `Host` taken from
//! the configured default domain, so a backend answered as if the client had
//! asked for a different site. On a cache node a login POST sent by a browser
//! over HTTP/2 passed the origin's cross-site check and the same POST over
//! HTTP/3 was answered 403, because the backend saw the default domain instead
//! of the browser's authority.
//!
//! These tests drive all three protocols against a backend that echoes the
//! `Host` it received, first directly and then through one cache-to-origin hop,
//! and assert the echo is the client's authority in every case.

#![allow(
    clippy::disallowed_methods,
    reason = "test code: threads, sleeps and blocking clients drive the service from outside"
)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::StreamOwned;

use m6_core::testkit::{binary, claim_port, PortClaim, Service};
use m6_http_lib::forward::HttpRequest;
use m6_http_lib::h2s_client::H2sTlsClientConn;
use m6_http_lib::probe;

/// The client's authority, distinct from the configured default domain
/// (`localhost`) so a test fails when the edge falls back to it.
const AUTHORITY: &str = "example.com";

// ── The backend: echoes the `Host` it received ───────────────────────────────

/// Bind `path` to a backend that answers 200 with the `Host` header it read as
/// the body, so the test asserts the actual value the backend saw.
fn start_host_echo_backend(path: &Path) {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).expect("bind echo backend");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(|| echo_one(stream));
        }
    });
}

fn echo_one(mut stream: UnixStream) {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
        if head.len() > 64 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head);
    let host = text
        .lines()
        .find_map(|line| {
            let line = line.to_ascii_lowercase();
            line.strip_prefix("host:").map(|v| v.trim().to_string())
        })
        .unwrap_or_else(|| "<no-host>".to_string());
    let body = host.into_bytes();
    // `no-store` so a response is never cached: every request in the chain
    // test must reach the backend, or a cache hit would mask a forwarding bug.
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

// ── TLS fixtures ──────────────────────────────────────────────────────────────

fn generate_cert() -> (String, String, Vec<u8>) {
    let cert =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .expect("self-signed cert");
    (
        cert.cert.pem(),
        cert.key_pair.serialize_pem(),
        cert.cert.der().to_vec(),
    )
}

fn trusting_client(cert_der: &[u8]) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(cert_der.to_vec()))
        .expect("trust the run's own cert");
    Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

// ── HTTP/1.1 client ───────────────────────────────────────────────────────────

fn h1_get(port: u16, tls: &Arc<rustls::ClientConfig>) -> String {
    let tcp = TcpStream::connect(format!("127.0.0.1:{port}")).expect("tcp connect");
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1".to_string()).unwrap();
    let conn = rustls::ClientConnection::new(Arc::clone(tls), name).unwrap();
    let mut stream = StreamOwned::new(conn, tcp);
    stream
        .write_all(
            format!("GET / HTTP/1.1\r\nHost: {AUTHORITY}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .unwrap();
    stream.flush().unwrap();

    let mut raw = Vec::new();
    match stream.read_to_end(&mut raw) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {}
        Err(e) => panic!("TLS read: {e}"),
    }
    let text = String::from_utf8_lossy(&raw);
    let end = text.find("\r\n\r\n").unwrap_or(raw.len());
    text[end + 4..].to_string()
}

// ── HTTP/2 client: `:authority` only, no `Host` ──────────────────────────────

/// `GET /` over HTTP/2 carrying only `:authority`, exactly as a browser sends
/// it: `original_host` is empty, so the client synthesises no `Host` header and
/// the edge must fill it from `:authority`.
fn h2_get(port: u16) -> String {
    let cfg = probe::tls_config(b"h2");
    let mut conn = H2sTlsClientConn::connect("127.0.0.1", port, cfg)
        .map_err(|e| e.to_string())
        .unwrap();
    let req = HttpRequest {
        method: "GET".to_string(),
        path: "/".to_string(),
        query: None,
        version: "HTTP/2".to_string(),
        headers: vec![],
        body: vec![],
    };
    let stream_id = conn
        .dispatch(&req, AUTHORITY, "127.0.0.1", "", None)
        .map_err(|e| e.to_string())
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        conn.drive();
        if let Some(done) = conn
            .drain_completions()
            .into_iter()
            .find(|c| c.stream_id == stream_id)
        {
            return match done.result {
                Ok(r) => String::from_utf8_lossy(&r.body).into_owned(),
                Err(e) => panic!("h2 response: {e}"),
            };
        }
        if Instant::now() >= deadline {
            panic!("h2 timeout on stream {stream_id}");
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

// ── HTTP/3 client ─────────────────────────────────────────────────────────────

fn quic_flush(conn: &mut quiche::Connection, udp: &UdpSocket, out: &mut [u8]) {
    while let Ok((n, info)) = conn.send(out) {
        let _ = udp.send_to(&out[..n], info.to);
    }
}

/// `GET /` over HTTP/3 with only `:authority`, returning the response body.
fn h3_get(port: u16) -> Result<String, String> {
    let server_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    udp.set_nonblocking(true).unwrap();
    let local = udp.local_addr().unwrap();

    let mut config = quiche::Config::new(quiche::PROTOCOL_VERSION).map_err(|e| e.to_string())?;
    config
        .set_application_protos(quiche::h3::APPLICATION_PROTOCOL)
        .map_err(|e| e.to_string())?;
    config.set_max_idle_timeout(10_000);
    config.set_initial_max_data(10_000_000);
    config.set_initial_max_stream_data_bidi_local(1_000_000);
    config.set_initial_max_stream_data_bidi_remote(1_000_000);
    config.set_initial_max_stream_data_uni(1_000_000);
    config.set_initial_max_streams_bidi(1000);
    config.set_initial_max_streams_uni(100);
    config.grease(false);
    config.verify_peer(false);
    config.set_initial_congestion_window_packets(100);

    let scid_bytes = [9u8; quiche::MAX_CONN_ID_LEN];
    let scid = quiche::ConnectionId::from_ref(&scid_bytes);
    let mut conn = quiche::connect(Some("localhost"), &scid, local, server_addr, &mut config)
        .map_err(|e| format!("h3 connect: {e}"))?;

    let mut h3: Option<quiche::h3::Connection> = None;
    let mut buf = vec![0u8; 65536];
    let mut out = vec![0u8; 1350];
    let mut sent = false;
    let mut body = Vec::new();
    let mut done = false;
    let deadline = Instant::now() + Duration::from_secs(30);

    loop {
        conn.on_timeout();
        quic_flush(&mut conn, &udp, &mut out);

        loop {
            match udp.recv_from(&mut buf) {
                Ok((n, from)) => {
                    let info = quiche::RecvInfo { from, to: local };
                    if conn.recv(&mut buf[..n], info).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(format!("h3 recv: {e}")),
            }
        }

        if conn.is_closed() {
            return Err("h3 connection closed before a response".to_string());
        }

        if conn.is_established() && h3.is_none() {
            let cfg = quiche::h3::Config::new().map_err(|e| e.to_string())?;
            h3 = Some(
                quiche::h3::Connection::with_transport(&mut conn, &cfg)
                    .map_err(|e| format!("h3 init: {e}"))?,
            );
        }

        if let Some(ref mut h3c) = h3 {
            if !sent {
                let headers = vec![
                    quiche::h3::Header::new(b":method", b"GET"),
                    quiche::h3::Header::new(b":path", b"/"),
                    quiche::h3::Header::new(b":scheme", b"https"),
                    quiche::h3::Header::new(b":authority", AUTHORITY.as_bytes()),
                ];
                match h3c.send_request(&mut conn, &headers, true) {
                    Ok(_) => sent = true,
                    Err(quiche::h3::Error::StreamBlocked) => {}
                    Err(e) => return Err(format!("h3 send_request: {e}")),
                }
            }

            loop {
                match h3c.poll(&mut conn) {
                    Ok((_, quiche::h3::Event::Headers { .. })) => {}
                    Ok((sid, quiche::h3::Event::Data)) => {
                        let mut tmp = [0u8; 4096];
                        while let Ok(n) = h3c.recv_body(&mut conn, sid, &mut tmp) {
                            if n == 0 {
                                break;
                            }
                            body.extend_from_slice(&tmp[..n]);
                        }
                    }
                    Ok((_, quiche::h3::Event::Finished)) => done = true,
                    Ok(_) => {}
                    Err(quiche::h3::Error::Done) => break,
                    Err(e) => return Err(format!("h3 poll: {e}")),
                }
            }
        }

        quic_flush(&mut conn, &udp, &mut out);
        if done {
            return Ok(String::from_utf8_lossy(&body).into_owned());
        }
        if Instant::now() >= deadline {
            return Err("h3 timeout".to_string());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

// ── The running instances ─────────────────────────────────────────────────────

/// One `m6-http` process with the host-echo backend, reachable over h1, h2 and
/// h3 on one port.
struct Instance {
    port: u16,
    tls: Arc<rustls::ClientConfig>,
    _svc: Service,
    _claim: PortClaim,
    _tmp: tempfile::TempDir,
}

fn write_site(dir: &Path, backend: &str, socket: &str, extra: &str) {
    std::fs::write(
        dir.join("site.toml"),
        format!(
            r#"
[site]
name   = "host-consistency"
domain = "localhost"

[errors]
mode = "internal"

[log]
level  = "warn"

[analytics]
enabled = false

[rate_limit]
enabled = false

[[backend]]
name    = "{backend}"
sockets = "{socket}"

[[route]]
path    = "/"
backend = "{backend}"
{extra}
"#
        ),
    )
    .unwrap();
}

impl Instance {
    fn start_echo() -> Instance {
        rustls::crypto::aws_lc_rs::default_provider()
            .install_default()
            .ok();

        let tmp = tempfile::Builder::new()
            .prefix("m6hc-")
            .tempdir()
            .expect("tempdir");
        let base = tmp.path();

        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // A short name under /tmp: `sockaddr_un` caps at 104 bytes on macOS.
        let socket = PathBuf::from(format!("/tmp/m6hc-{}-{n}.sock", std::process::id()));
        start_host_echo_backend(&socket);

        let (cert_pem, key_pem, cert_der) = generate_cert();
        std::fs::write(base.join("cert.pem"), &cert_pem).unwrap();
        std::fs::write(base.join("key.pem"), &key_pem).unwrap();

        let claim = claim_port();
        let port = claim.port();

        let site = base.join("site");
        std::fs::create_dir_all(&site).unwrap();
        write_site(&site, "echo", socket.to_str().unwrap(), "");

        let system = base.join("system.toml");
        std::fs::write(
            &system,
            format!(
                "[server]\nbind = \"127.0.0.1:{port}\"\ntls_cert = \"{}\"\ntls_key = \"{}\"\n\n[node]\nname = \"test-node\"\n",
                base.join("cert.pem").display(),
                base.join("key.pem").display(),
            ),
        )
        .unwrap();

        let mut svc = Service::spawn(
            "m6-http",
            Command::new(binary("m6-http")).args([
                site.to_str().unwrap(),
                system.to_str().unwrap(),
                "--log-level",
                "warn",
            ]),
        );
        svc.wait_for_tcp(port, m6_core::testkit::STARTUP_BOUND);

        Instance {
            port,
            tls: trusting_client(&cert_der),
            _svc: svc,
            _claim: claim,
            _tmp: tmp,
        }
    }

    fn echo(&self) -> [String; 3] {
        [
            h1_get(self.port, &self.tls),
            h2_get(self.port),
            h3_get(self.port).expect("the h3 request completes"),
        ]
    }
}

/// A cache node forwarding to an origin over h2s, so the backend is reached
/// through one hop exactly as a production cache forwards a miss.
struct Chain {
    port: u16,
    tls: Arc<rustls::ClientConfig>,
    _cache: Service,
    _origin: Service,
    _cache_claim: PortClaim,
    _origin_claim: PortClaim,
    _tmp: tempfile::TempDir,
}

impl Chain {
    fn start() -> Chain {
        rustls::crypto::aws_lc_rs::default_provider()
            .install_default()
            .ok();

        let tmp = tempfile::Builder::new()
            .prefix("m6hcc-")
            .tempdir()
            .expect("tempdir");
        let base = tmp.path();

        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let socket = PathBuf::from(format!("/tmp/m6hcc-{}-{n}.sock", std::process::id()));
        start_host_echo_backend(&socket);

        let (cert_pem, key_pem, cert_der) = generate_cert();
        std::fs::write(base.join("cert.pem"), &cert_pem).unwrap();
        std::fs::write(base.join("key.pem"), &key_pem).unwrap();

        let origin_claim = claim_port();
        let origin_port = origin_claim.port();
        let cache_claim = claim_port();
        let cache_port = cache_claim.port();

        // The origin: a normal edge with the echo backend.
        let origin_site = base.join("origin-site");
        std::fs::create_dir_all(&origin_site).unwrap();
        write_site(&origin_site, "echo", socket.to_str().unwrap(), "");

        let origin_system = base.join("origin-system.toml");
        std::fs::write(
            &origin_system,
            format!(
                "[server]\nbind = \"127.0.0.1:{origin_port}\"\ntls_cert = \"{}\"\ntls_key = \"{}\"\n\n[node]\nname = \"origin\"\n",
                base.join("cert.pem").display(),
                base.join("key.pem").display(),
            ),
        )
        .unwrap();

        let mut origin = Service::spawn(
            "m6-http",
            Command::new(binary("m6-http")).args([
                origin_site.to_str().unwrap(),
                origin_system.to_str().unwrap(),
                "--log-level",
                "warn",
            ]),
        );
        origin.wait_for_tcp(origin_port, m6_core::testkit::STARTUP_BOUND);

        // The cache: forwards every request to the origin over h2s.
        let cache_site = base.join("cache-site");
        std::fs::create_dir_all(&cache_site).unwrap();
        std::fs::write(
            cache_site.join("site.toml"),
            format!(
                r#"
[site]
name   = "cache"
domain = "localhost"

[errors]
mode = "internal"

[log]
level  = "warn"

[analytics]
enabled = false

[rate_limit]
enabled = false

[[backend]]
name            = "origin"
url             = "h2s://127.0.0.1:{origin_port}"
tls_skip_verify = true

[[route]]
path    = "/"
backend = "origin"
"#
            ),
        )
        .unwrap();

        let cache_system = base.join("cache-system.toml");
        std::fs::write(
            &cache_system,
            format!(
                "[server]\nbind = \"127.0.0.1:{cache_port}\"\ntls_cert = \"{}\"\ntls_key = \"{}\"\n\n[node]\nname = \"cache\"\n",
                base.join("cert.pem").display(),
                base.join("key.pem").display(),
            ),
        )
        .unwrap();

        let mut cache = Service::spawn(
            "m6-http",
            Command::new(binary("m6-http")).args([
                cache_site.to_str().unwrap(),
                cache_system.to_str().unwrap(),
                "--log-level",
                "warn",
            ]),
        );
        cache.wait_for_tcp(cache_port, m6_core::testkit::STARTUP_BOUND);

        Chain {
            port: cache_port,
            tls: trusting_client(&cert_der),
            _cache: cache,
            _origin: origin,
            _cache_claim: cache_claim,
            _origin_claim: origin_claim,
            _tmp: tmp,
        }
    }

    fn echo(&self) -> [String; 3] {
        [
            h1_get(self.port, &self.tls),
            h2_get(self.port),
            h3_get(self.port).expect("the h3 request completes"),
        ]
    }
}

// ── The assertions ───────────────────────────────────────────────────────────

#[test]
fn the_backend_receives_the_clients_host_on_all_three_protocols() {
    let edge = Instance::start_echo();
    for (protocol, echo) in ["HTTP/1.1", "HTTP/2", "HTTP/3"]
        .into_iter()
        .zip(edge.echo())
    {
        assert_eq!(
            echo, AUTHORITY,
            "{protocol}: the backend saw a Host other than the client's authority"
        );
    }
}

#[test]
fn the_backend_receives_the_clients_host_through_one_cache_hop() {
    let chain = Chain::start();
    for (protocol, echo) in ["HTTP/1.1", "HTTP/2", "HTTP/3"]
        .into_iter()
        .zip(chain.echo())
    {
        assert_eq!(
            echo, AUTHORITY,
            "{protocol}: through a cache hop the backend saw a Host other than \
             the client's authority"
        );
    }
}
