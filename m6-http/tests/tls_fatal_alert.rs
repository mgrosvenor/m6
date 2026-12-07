//! m6-http sends the fatal TLS alert a failed handshake owes, rather than
//! dropping it and leaving the peer on an open socket.
//!
//! # Why this test exists
//!
//! `advance_tls` (m6-http/src/http11.rs) returns early on a handshake error,
//! before `drain_writes` can flush rustls's outgoing buffer. rustls has queued
//! the fatal alert by then (`wants_write` is true), so the peer is owed an
//! `unexpected_message` or similar alert and instead gets nothing: neither an
//! alert nor a close. TLS-Anvil reports it as "Expected a fatal alert but no
//! messages have been received and socket is still open", and tlsfuzzer reports
//! it as an abrupt close or a timeout, on the same defect.
//!
//! A ChangeCipherSpec as the first record reproduces it deterministically:
//! rustls rejects it with `IllegalMiddleboxChangeCipherSpec`, which is a fatal
//! `unexpected_message` alert. The fix flushes rustls's queued alert before
//! tearing the connection down; this test asserts the observable outcome.

#![allow(
    clippy::disallowed_methods,
    reason = "test code: threads, sleeps and blocking clients drive the service from outside"
)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use m6_core::testkit::{claim_port, PortClaim, Service};

struct Fixture {
    _dir: tempfile::TempDir,
    site: PathBuf,
    system: PathBuf,
    port: PortClaim,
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
        // No backends: the handshake fails before any request is made, so there
        // is nothing for the edge to route to.
        std::fs::write(
            site.join("site.toml"),
            "[site]\nname = \"fatal-alert\"\ndomain = \"localhost\"\n\n\
             [analytics]\nenabled = false\n\n\
             [log]\nlevel = \"warn\"\n\n\
             [rate_limit]\nenabled = false\n",
        )
        .expect("write site.toml");
        std::fs::write(
            d.join("system.toml"),
            format!(
                "[server]\nbind = \"{}\"\ntls_cert = \"{}\"\ntls_key = \"{}\"\n\n\
                 [node]\nname = \"fatal-alert\"\n",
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
            _dir: dir,
        }
    }

    fn start(&self) -> Service {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_m6-http"));
        cmd.arg(&self.site)
            .arg(&self.system)
            .current_dir(self._dir.path());
        let mut svc = Service::spawn("m6-http-fatal-alert", &mut cmd);
        svc.wait_for_tcp(self.port.port(), m6_core::testkit::STARTUP_BOUND);
        svc
    }
}

/// A ChangeCipherSpec record, which rustls rejects during a TLS 1.3 handshake
/// with a fatal `unexpected_message` alert (RFC 8446 section 5).
const BARE_CCS: &[u8] = &[0x14, 0x03, 0x03, 0x00, 0x01, 0x01];

/// The fatal `unexpected_message` alert rustls owes for that record: alert
/// content type, TLS 1.2 record version, length 2, level fatal, description
/// unexpected_message.
const EXPECTED_ALERT: &[u8] = &[0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x0a];

#[test]
fn a_failed_handshake_flushes_its_fatal_alert() {
    let fx = Fixture::new();
    let _svc = fx.start();

    let mut stream = TcpStream::connect(("127.0.0.1", fx.port.port())).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .expect("read timeout");
    stream.write_all(BARE_CCS).expect("send the CCS record");

    let mut got = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let mut buf = [0u8; 64];
        match stream.read(&mut buf) {
            Ok(0) => break, // the peer closed: also a defect, no alert bytes
            Ok(n) => {
                got.extend_from_slice(&buf[..n]);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(_) => break,
        }
    }

    assert!(
        got.starts_with(EXPECTED_ALERT),
        "a failed handshake must flush its fatal alert; read {} byte(s): {}",
        got.len(),
        hex(got)
    );
}

fn hex(bytes: Vec<u8>) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join("")
}

/// A fatal alert is the first thing a failed handshake sends, and it must be
/// the last: the connection has to close after it, not stay open behind the
/// alert until the read timeout reaps it.
///
/// The accept path eagerly pumps the first handshake flight (the ClientHello is
/// already buffered on loopback), and it used to discard the error from that
/// pump. rustls had already queued and flushed the fatal alert, so the peer got
/// the alert and then nothing: the connection sat in the table, still
/// handshaking, until the read timeout. This test reads the alert and then
/// requires EOF, which is the observable close.
#[test]
fn a_failed_handshake_closes_after_its_fatal_alert() {
    let fx = Fixture::new();
    let _svc = fx.start();

    let mut stream = TcpStream::connect(("127.0.0.1", fx.port.port())).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("read timeout");
    stream.write_all(BARE_CCS).expect("send the CCS record");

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

    assert!(
        got.starts_with(EXPECTED_ALERT),
        "the fatal alert must come first; read {} byte(s): {}",
        got.len(),
        hex(got)
    );
    assert!(
        eof,
        "the connection must close after the fatal alert; read {} byte(s) and the socket stayed open",
        got.len()
    );
}
