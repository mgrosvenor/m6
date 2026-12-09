//! m6-http sends close_notify only on a graceful close, never after it has
//! received a fatal alert or hit another TLS error.
//!
//! # Why this test exists
//!
//! RFC 8446 section 6.2: on transmission or receipt of a fatal alert, both
//! parties must close the connection immediately and send no further messages.
//! `close_one` (m6-http/src/http11.rs) used to call rustls's
//! `send_close_notify` on every teardown. rustls only makes that a no-op after
//! a fatal alert it sent itself, so a fatal alert received from the peer still
//! got a close_notify in reply. tlsfuzzer's `test-tls13-unencrypted-alert.py`
//! failed on both of its cases: an unencrypted alert during the handshake and
//! an encrypted alert after it, each followed by the expected immediate close.
//!
//! The fix records the TLS error on the connection and skips close_notify in
//! `close_one` when one has been seen. This test drives both alert shapes and
//! asserts the observable outcome: the server sends no bytes and closes.

#![allow(
    clippy::disallowed_methods,
    reason = "test code: threads, sleeps and blocking clients drive the service from outside"
)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
        std::fs::write(
            site.join("site.toml"),
            "[site]\nname = \"no-close-notify-after-alert\"\ndomain = \"localhost\"\n\n\
             [analytics]\nenabled = false\n\n\
             [log]\nlevel = \"warn\"\n\n\
             [rate_limit]\nenabled = false\n",
        )
        .expect("write site.toml");
        std::fs::write(
            d.join("system.toml"),
            format!(
                "[server]\nbind = \"{}\"\ntls_cert = \"{}\"\ntls_key = \"{}\"\n\n\
                 [node]\nname = \"no-close-notify-after-alert\"\n",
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
        let mut svc = Service::spawn("m6-http-no-close-notify", &mut cmd);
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
    // The encrypted-alert test builds one record from the handshake's own
    // transmit secrets, which rustls exposes only when this is enabled.
    config.enable_secret_extraction = true;
    Arc::new(config)
}

/// A plaintext fatal alert record: alert content type, TLS record version, a
/// two-byte body of level fatal and description handshake_failure.
const PLAINTEXT_FATAL_ALERT: &[u8] = &[0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x28];

/// Read the socket to its end, returning the bytes seen and whether EOF
/// arrived. A read timeout of a few hundred milliseconds makes the loop bound
/// while the server is expected to close promptly.
/// Consume the server's post-handshake bytes (rustls sends a NewSessionTicket
/// right after the handshake) until the socket has been quiet for a while, so
/// the alert test reads only what the server sends after the alert: nothing.
fn drain_until_quiet(stream: &mut TcpStream) {
    stream
        .set_read_timeout(Some(Duration::from_millis(50)))
        .expect("read timeout");
    let mut last = Instant::now();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => last = Instant::now(),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if last.elapsed() >= Duration::from_millis(500) {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                if last.elapsed() >= Duration::from_millis(500) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

fn read_to_end(stream: &mut TcpStream) -> (Vec<u8>, bool) {
    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .expect("read timeout");
    let mut got = Vec::new();
    let mut eof = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let mut buf = [0u8; 64];
        match stream.read(&mut buf) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(_) => break,
        }
    }
    (got, eof)
}

#[test]
fn an_unencrypted_fatal_alert_during_the_handshake_gets_no_close_notify() {
    let fx = Fixture::new();
    let _svc = fx.start();

    let mut stream = TcpStream::connect(("127.0.0.1", fx.port.port())).expect("connect");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    stream
        .write_all(PLAINTEXT_FATAL_ALERT)
        .expect("send the fatal alert");

    let (got, eof) = read_to_end(&mut stream);
    assert!(
        got.is_empty(),
        "no bytes may follow a fatal alert; read {} byte(s): {}",
        got.len(),
        hex(&got)
    );
    assert!(eof, "the server must close after the peer's fatal alert");
}

#[test]
fn an_encrypted_fatal_alert_after_the_handshake_gets_no_close_notify() {
    let fx = Fixture::new();
    let _svc = fx.start();

    let tcp = TcpStream::connect(("127.0.0.1", fx.port.port())).expect("connect");
    tcp.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    tcp.set_write_timeout(Some(Duration::from_secs(10)))
        .expect("write timeout");
    tcp.set_nodelay(true).expect("nodelay");

    let name = rustls::pki_types::ServerName::try_from("localhost").expect("server name");
    let mut conn = rustls::ClientConnection::new(client_config(&fx.cert_der), name)
        .expect("client connection");
    let mut tcp = tcp;
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp).expect("tls handshake io");
    }
    // The server sends a NewSessionTicket in a separate record after its
    // Finished. Drain it before the alert so the post-alert read sees only
    // what the server sends in reply to the alert: nothing.
    drain_until_quiet(&mut tcp);

    // Build the encrypted fatal alert from the handshake's own transmit
    // secrets. rustls does not expose a way to send an arbitrary alert, so the
    // test uses the public record layer: the negotiated cipher suite's AEAD
    // algorithm encrypts one alert record under the extracted traffic key and
    // sequence number.
    let suite = conn
        .negotiated_cipher_suite()
        .expect("a negotiated cipher suite")
        .tls13()
        .expect("the handshake negotiates TLS 1.3");
    let secrets = conn
        .dangerous_extract_secrets()
        .expect("extracted traffic secrets");
    let (seq, traffic) = secrets.tx;
    let (key, iv) = match traffic {
        rustls::ConnectionTrafficSecrets::Aes128Gcm { key, iv }
        | rustls::ConnectionTrafficSecrets::Aes256Gcm { key, iv }
        | rustls::ConnectionTrafficSecrets::Chacha20Poly1305 { key, iv } => (key, iv),
        _ => panic!("rustls extracted an unknown traffic secret variant"),
    };
    let mut encrypter = suite.aead_alg.encrypter(key, iv);
    let alert = [0x02u8, 0x28]; // level fatal, description handshake_failure
    let record = rustls::crypto::cipher::OutboundPlainMessage {
        typ: rustls::ContentType::Alert,
        version: rustls::ProtocolVersion::TLSv1_3,
        payload: rustls::crypto::cipher::OutboundChunks::Single(&alert),
    };
    let opaque = encrypter.encrypt(record, seq).expect("encrypt the alert");
    tcp.write_all(&opaque.encode()).expect("send the alert");
    tcp.flush().expect("flush the alert");

    let (got, eof) = read_to_end(&mut tcp);
    assert!(
        got.is_empty(),
        "no bytes may follow a fatal alert; read {} byte(s): {}",
        got.len(),
        hex(&got)
    );
    assert!(eof, "the server must close after the peer's fatal alert");
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join("")
}
