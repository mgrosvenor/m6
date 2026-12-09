//! m6-http sends a TLS close_notify before closing a connection it owns.
//!
//! # Why this test exists
//!
//! `close_one` (m6-http/src/http11.rs) tears a TLS connection down by dropping
//! its socket. The peer then sees a bare TCP FIN, which rustls reports as
//! `UnexpectedEof` rather than a clean close. RFC 5246 7.2.1 and RFC 8446 6
//! require each party to send close_notify before closing its write side, and
//! TLS-Anvil fails m6-http on the two templates that check exactly this:
//! `tls12.rfc5246.AlertProtocol.closeNotify` and
//! `tls13.rfc8446.AlertProtocol.sendsCloseNotify`.
//!
//! The fix calls `ServerConnection::send_close_notify` and flushes rustls's
//! outgoing buffer, bounded and non-blocking, before the socket drops. This
//! test drives a real handshake and request and asserts the observable
//! outcome: a rustls client reading to end sees a clean close (`Ok(0)`) rather
//! than `UnexpectedEof`, which is rustls's word for "TCP closed without a
//! close_notify".

#![allow(
    clippy::disallowed_methods,
    reason = "test code: threads, sleeps and blocking clients drive the service from outside"
)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use m6_core::testkit::{claim_port, PortClaim, Service};

struct Fixture {
    _dir: tempfile::TempDir,
    site: PathBuf,
    system: PathBuf,
    port: PortClaim,
    cert_der: Vec<u8>,
}

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::tempdir_in(m6_core::testkit::socket_scratch_root()).expect("tempdir");
        let d = dir.path();
        let cert = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
        ])
        .expect("rcgen");
        std::fs::write(d.join("cert.pem"), cert.cert.pem()).expect("write cert");
        std::fs::write(d.join("key.pem"), cert.key_pair.serialize_pem()).expect("write key");

        let port = claim_port();
        let site = d.join("site");
        std::fs::create_dir_all(&site).expect("site directory");
        // `/health` is answered ahead of routing, the cache and every backend,
        // so the request completes with no backend configured.
        std::fs::write(
            site.join("site.toml"),
            "[site]\nname = \"close-notify\"\ndomain = \"localhost\"\n\n\
             [analytics]\nenabled = false\n\n\
             [log]\nlevel = \"warn\"\n\n\
             [rate_limit]\nenabled = false\n",
        )
        .expect("write site.toml");
        std::fs::write(
            d.join("system.toml"),
            format!(
                "[server]\nbind = \"{}\"\ntls_cert = \"{}\"\ntls_key = \"{}\"\n\n\
                 [node]\nname = \"close-notify\"\n",
                port.addr(),
                d.join("cert.pem").display(),
                d.join("key.pem").display()
            ),
        )
        .expect("write system.toml");

        Fixture {
            site,
            system: d.join("system.toml"),
            port,
            cert_der: cert.cert.der().to_vec(),
            _dir: dir,
        }
    }

    fn start(&self) -> Service {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_m6-http"));
        cmd.arg(&self.site)
            .arg(&self.system)
            .current_dir(self._dir.path());
        let mut svc = Service::spawn("m6-http-close-notify", &mut cmd);
        svc.wait_for_tcp(self.port.port(), m6_core::testkit::STARTUP_BOUND);
        svc
    }
}

/// A client that trusts the one certificate the test generated.
fn client_config(cert_der: &[u8]) -> Arc<rustls::ClientConfig> {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .ok();
    let mut store = rustls::RootCertStore::empty();
    store
        .add(rustls::pki_types::CertificateDer::from(cert_der.to_vec()))
        .expect("trust anchor");
    let mut config = rustls::ClientConfig::builder()
        .with_root_certificates(store)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

/// One HTTP/1.1-over-TLS request with `Connection: close`, reading to end.
///
/// `Ok(status)` means the body arrived and the connection closed cleanly: the
/// client saw the close_notify and rustls returned `Ok(0)`, not
/// `UnexpectedEof`. `Err(kind)` is a read failure, which is exactly what a
/// bare FIN would produce, and `Err(None)` means the response head was not
/// understood.
fn request(port: u16, cert_der: &[u8]) -> Result<u16, Option<std::io::ErrorKind>> {
    let tcp = TcpStream::connect(("127.0.0.1", port)).map_err(|e| Some(e.kind()))?;
    tcp.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| Some(e.kind()))?;
    tcp.set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| Some(e.kind()))?;
    tcp.set_nodelay(true).map_err(|e| Some(e.kind()))?;
    let name = rustls::pki_types::ServerName::try_from("localhost").map_err(|_| None)?;
    let conn = rustls::ClientConnection::new(client_config(cert_der), name).map_err(|_| None)?;
    let mut stream = rustls::StreamOwned::new(conn, tcp);

    let request =
        format!("GET /health HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|e| Some(e.kind()))?;
    stream.flush().map_err(|e| Some(e.kind()))?;

    let mut body = Vec::new();
    stream.read_to_end(&mut body).map_err(|e| Some(e.kind()))?;

    let head = String::from_utf8_lossy(&body);
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or(None)?;
    Ok(status)
}

#[test]
fn a_server_close_sends_close_notify_before_the_fin() {
    let fx = Fixture::new();
    let _svc = fx.start();

    match request(fx.port.port(), &fx.cert_der) {
        Ok(status) => assert_eq!(status, 200, "the request should reach /health"),
        Err(Some(kind)) => panic!(
            "the connection must close cleanly with a close_notify, but the read failed with {kind:?}"
        ),
        Err(None) => panic!("the response head was not understood"),
    }
}
