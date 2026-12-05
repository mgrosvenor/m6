//! The browser refresh flow, end to end: a real `m6-auth-server`, a real
//! `m6-http` edge and a real `m6-file` backend, with a client that follows the
//! redirects the way a browser does.
//!
//! The scenario pinned here: a browser whose session cookie is gone but whose
//! refresh cookie is still valid asks for a protected page, and ends up served
//! that page with a 200 after two redirects (edge → refresh → back to the
//! page). The wrong outcome it catches: any half of the flow working in
//! isolation while the wiring between the edge's `refresh_path?next=` and the
//! auth server's GET refresh breaks the round trip.

#![allow(
    clippy::disallowed_methods,
    reason = "test code: blocking TLS clients and subprocesses drive the services from outside"
)]

use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use rustls::StreamOwned;

use m6_core::testkit::{binary, claim_port, PortClaim, Service};

const ISSUER: &str = "test.example.com";

fn generate_tls_cert() -> (String, String, Vec<u8>) {
    let ck =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .expect("rcgen");
    let der = ck.cert.der().to_vec();
    (ck.cert.pem(), ck.key_pair.serialize_pem(), der)
}

fn generate_rsa_keys() -> (String, String) {
    let dir = tempfile::Builder::new()
        .prefix("auth-")
        .tempdir_in(m6_core::testkit::socket_scratch_root())
        .unwrap();
    let key_path = dir.path().join("test.key");
    let pub_path = dir.path().join("test.pub");
    Command::new("openssl")
        .args(["genrsa", "-out"])
        .arg(&key_path)
        .arg("2048")
        .output()
        .expect("openssl genrsa");
    Command::new("openssl")
        .args(["rsa", "-in"])
        .arg(&key_path)
        .arg("-pubout")
        .arg("-out")
        .arg(&pub_path)
        .output()
        .expect("openssl rsa -pubout");
    let private = std::fs::read_to_string(&key_path).unwrap();
    let public = std::fs::read_to_string(&pub_path).unwrap();
    (private, public)
}

fn tls_client_config(cert_der: &[u8]) -> Arc<rustls::ClientConfig> {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .ok();
    let cert = rustls::pki_types::CertificateDer::from(cert_der.to_vec());
    let mut store = rustls::RootCertStore::empty();
    store.add(cert).unwrap();
    Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(store)
            .with_no_client_auth(),
    )
}

struct HttpResponse {
    status: u16,
    headers: String,
}

impl HttpResponse {
    fn header_value(&self, name: &str) -> Option<String> {
        let want = format!("{}:", name.to_ascii_lowercase());
        self.headers
            .split("\r\n")
            .skip(1)
            .find(|l| l.to_ascii_lowercase().starts_with(&want))
            .and_then(|l| l.split_once(':').map(|(_, v)| v.trim().to_string()))
    }

    /// The value of the first `Set-Cookie: name=...` field, with its attributes
    /// stripped, or `None`.
    fn cookie_value(&self, name: &str) -> Option<String> {
        self.headers
            .split("\r\n")
            .skip(1)
            .filter(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
            .filter_map(|l| l.split_once(':').map(|(_, v)| v.trim().to_string()))
            .find_map(|v| {
                let first = v.split(';').next()?.trim();
                first.strip_prefix(&format!("{name}=")).map(str::to_string)
            })
    }
}

/// One HTTP/1.1-over-TLS request on a fresh connection.
fn request(
    port: u16,
    tls: &Arc<rustls::ClientConfig>,
    method: &str,
    path: &str,
    extra: &[(&str, &str)],
    body: Option<&str>,
) -> HttpResponse {
    let Ok(tcp) = TcpStream::connect(("127.0.0.1", port)) else {
        return HttpResponse {
            status: 0,
            headers: "<no tcp connection>".to_string(),
        };
    };
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1".to_string()).unwrap();
    let conn = rustls::ClientConnection::new(tls.clone(), name).unwrap();
    let mut stream = StreamOwned::new(conn, tcp);

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n");
    for (k, v) in extra {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(body) = body {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("Connection: close\r\n\r\n");
    if let Some(body) = body {
        req.push_str(body);
    }
    stream.write_all(req.as_bytes()).unwrap();
    stream.flush().unwrap();

    let mut raw = Vec::new();
    match stream.read_to_end(&mut raw) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {}
        Err(e) => {
            return HttpResponse {
                status: 0,
                headers: format!("<read error: {e}>"),
            }
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let end = text.find("\r\n\r\n").unwrap_or(raw.len());
    let headers = text[..end].to_string();
    let status = headers
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    HttpResponse { status, headers }
}

struct Server {
    port: u16,
    cert_der: Vec<u8>,
    http: RefCell<Service>,
    _auth: Service,
    _file: Service,
    _dir: tempfile::TempDir,
    _port: PortClaim,
}

impl Server {
    fn tls(&self) -> Arc<rustls::ClientConfig> {
        tls_client_config(&self.cert_der)
    }
}

fn start_server() -> Server {
    let dir = tempfile::tempdir_in(m6_core::testkit::socket_scratch_root()).unwrap();
    let site = dir.path();

    let (cert_pem, key_pem, cert_der) = generate_tls_cert();
    std::fs::write(site.join("cert.pem"), &cert_pem).unwrap();
    std::fs::write(site.join("key.pem"), &key_pem).unwrap();

    std::fs::create_dir_all(site.join("public")).unwrap();
    std::fs::create_dir_all(site.join("private")).unwrap();
    std::fs::create_dir_all(site.join("configs")).unwrap();
    std::fs::create_dir_all(site.join("data")).unwrap();
    std::fs::write(site.join("public/open.txt"), b"PUBLIC CONTENT").unwrap();
    std::fs::write(site.join("private/secret.txt"), b"TOP SECRET").unwrap();

    // The auth service's two sockets, named so the login glob does not match
    // the check socket (the check socket's name begins with `check-`).
    let auth_sock = dir.path().join("m6-auth.sock");
    let auth_sock_glob = dir.path().join("m6-auth*.sock");
    let check_sock = dir.path().join("check-m6-auth.sock");
    let check_sock_glob = dir.path().join("check-m6-auth*.sock");

    let (private_pem, public_pem) = generate_rsa_keys();
    let private_key = dir.path().join("auth.pem");
    let public_key = dir.path().join("auth.pub");
    std::fs::write(&private_key, &private_pem).unwrap();
    std::fs::write(&public_key, &public_pem).unwrap();
    let db_path = site.join("data/auth.db");

    std::fs::write(
        site.join("configs/m6-auth.conf"),
        format!(
            "[storage]\npath = \"{db}\"\n\n[tokens]\naccess_ttl = 900\nrefresh_ttl = 2592000\nissuer = \"{issuer}\"\n\n[keys]\nprivate_key = \"{priv}\"\npublic_key = \"{pub}\"\n",
            db = db_path.display(),
            issuer = ISSUER,
            priv = private_key.display(),
            pub = public_key.display(),
        ),
    )
    .unwrap();

    // Seed the user through the CLI, the tool an operator uses, so the account
    // carries the role the protected route requires. The password is piped in,
    // the way the deploy does, because `--password <pw>` is removed.
    let mut cmd = Command::new(binary("m6-auth-cli"));
    cmd.arg(site.join("configs/m6-auth.conf"))
        .args([
            "user",
            "add",
            "alice",
            "--role",
            "admins",
            "--password-stdin",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().expect("spawn m6-auth-cli user add");
    child
        .stdin
        .take()
        .expect("the stdin pipe")
        .write_all(b"right\n")
        .expect("write the password");
    let seed = child.wait_with_output().expect("run m6-auth-cli user add");
    assert!(
        seed.status.success(),
        "seed user failed: {}",
        String::from_utf8_lossy(&seed.stderr)
    );

    let file_sock = dir.path().join("m6-file.sock");
    let file_sock_glob = dir.path().join("m6-file*.sock");

    std::fs::write(
        site.join("site.toml"),
        format!(
            r#"
[site]
name   = "auth-flow"
domain = "localhost"

[analytics]
enabled = false

[[backend]]
name    = "m6-file"
sockets = "{file_glob}"

[[backend]]
name    = "m6-auth"
sockets = "{auth_glob}"

[[backend]]
name    = "auth-check"
sockets = "{check_glob}"

[[route]]
path    = "/public/{{relpath}}"
backend = "m6-file"

[[route]]
path    = "/private/{{relpath}}"
backend = "m6-file"
require = "role:admins"

[[route]]
path    = "/auth/login"
backend = "m6-auth"

[[route]]
path    = "/auth/refresh"
backend = "m6-auth"

[[route]]
path    = "/auth/logout"
backend = "m6-auth"
"#,
            file_glob = file_sock_glob.display(),
            auth_glob = auth_sock_glob.display(),
            check_glob = check_sock_glob.display(),
        ),
    )
    .unwrap();

    std::fs::write(
        site.join("configs/m6-file.conf"),
        r#"
[[route]]
path = "/public/{*relpath}"
handler = "files"
root = "public/"

[[route]]
path = "/private/{*relpath}"
handler = "files"
root = "private/"
"#,
    )
    .unwrap();

    let claim = claim_port();
    let port = claim.port();
    std::fs::write(
        site.join("system.toml"),
        format!(
            r#"
[server]
bind     = "127.0.0.1:{port}"
tls_cert = "{cert}"
tls_key  = "{key}"

[node]
name = "test-node"

[auth]
backend = "auth-check"
"#,
            cert = site.join("cert.pem").display(),
            key = site.join("key.pem").display(),
        ),
    )
    .unwrap();

    let mut file_proc = Service::spawn(
        "m6-file",
        Command::new(binary("m6-file"))
            .arg(site)
            .arg(site.join("configs/m6-file.conf"))
            .env("M6_SOCKET_OVERRIDE", &file_sock),
    );
    file_proc.wait_for_path(&file_sock, m6_core::testkit::STARTUP_BOUND);

    let mut auth_proc = Service::spawn(
        "m6-auth-server",
        Command::new(binary("m6-auth-server"))
            .arg(site)
            .arg(site.join("configs/m6-auth.conf"))
            .env("M6_SOCKET_OVERRIDE", &auth_sock)
            .env("M6_CHECK_SOCKET_OVERRIDE", &check_sock),
    );
    auth_proc.wait_for_path(&auth_sock, m6_core::testkit::STARTUP_BOUND);
    auth_proc.wait_for_path(&check_sock, m6_core::testkit::STARTUP_BOUND);
    auth_proc.wait_for_started(m6_core::testkit::STARTUP_BOUND);

    let mut http_proc = Service::spawn(
        "m6-http",
        Command::new(binary("m6-http"))
            .arg(site)
            .arg(site.join("system.toml")),
    );
    http_proc.wait_for_tcp(port, m6_core::testkit::STARTUP_BOUND);

    let srv = Server {
        port,
        cert_der,
        http: RefCell::new(http_proc),
        _auth: auth_proc,
        _file: file_proc,
        _dir: dir,
        _port: claim,
    };
    let ready = m6_core::testkit::wait::until(m6_core::testkit::STARTUP_BOUND, || {
        request(srv.port, &srv.tls(), "GET", "/public/open.txt", &[], None).status == 200
    });
    assert!(
        ready,
        "m6-http never served a backend request\n--- output ---\n{}",
        srv.http.borrow().output()
    );
    srv
}

/// A browser whose session cookie is gone but whose refresh cookie is still
/// valid asks for a protected page and ends up served it: the edge redirects
/// to `refresh?next=<page>`, the GET refresh sets a new session cookie and
/// returns to `<page>`, and the page answers 200.
#[test]
fn a_valid_refresh_cookie_serves_the_protected_page() {
    let srv = start_server();
    let tls = srv.tls();

    // Log in over the form path, so the answer carries both cookies.
    let login = request(
        srv.port,
        &tls,
        "POST",
        "/auth/login",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some("username=alice&password=right"),
    );
    assert_eq!(login.status, 302, "login failed\n{}", login.headers);
    let refresh = login
        .cookie_value("refresh")
        .expect("login set a refresh cookie");

    // Step 1: ask for the protected page with only the refresh cookie (the
    // session cookie is gone). The edge redirects to the refresh path with
    // `next`.
    let first = request(
        srv.port,
        &tls,
        "GET",
        "/private/secret.txt",
        &[
            ("Accept", "text/html"),
            ("Cookie", &format!("refresh={refresh}")),
        ],
        None,
    );
    assert_eq!(
        first.status, 302,
        "the edge must redirect, not 401\n{}",
        first.headers
    );
    assert_eq!(
        first.header_value("Location").as_deref(),
        Some("/auth/refresh?next=/private/secret.txt"),
        "the edge must name the refresh path with next\n{}",
        first.headers
    );

    // Step 2: follow that redirect with the refresh cookie. The GET refresh
    // sets a new session cookie and returns to `next`.
    let refresh_resp = request(
        srv.port,
        &tls,
        "GET",
        "/auth/refresh?next=/private/secret.txt",
        &[("Cookie", &format!("refresh={refresh}"))],
        None,
    );
    assert_eq!(
        refresh_resp.status, 302,
        "the GET refresh must answer 302\n{}",
        refresh_resp.headers
    );
    assert_eq!(
        refresh_resp.header_value("Location").as_deref(),
        Some("/private/secret.txt"),
        "the refresh must return to next\n{}",
        refresh_resp.headers
    );
    let session = refresh_resp
        .cookie_value("session")
        .expect("the refresh set a new session cookie");

    // Step 3: follow back to the page with the new session cookie, and get the
    // page rather than another redirect.
    let final_resp = request(
        srv.port,
        &tls,
        "GET",
        "/private/secret.txt",
        &[
            ("Accept", "text/html"),
            ("Cookie", &format!("session={session}")),
        ],
        None,
    );
    assert_eq!(
        final_resp.status, 200,
        "the protected page must be served after the refresh\n{}",
        final_resp.headers
    );
}
