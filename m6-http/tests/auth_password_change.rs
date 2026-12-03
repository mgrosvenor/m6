//! The forced password change, end to end: a real `m6-auth-server`, a real
//! `m6-http` edge and a real `m6-file` backend, with a client that follows the
//! redirects the way a browser does.
//!
//! A login whose account has `must_change_password` set issues a normal
//! session and refresh token, but the edge refuses the session on every route
//! except the one whose `require` is `password-change`, and sends the browser
//! to the change page. The change itself is `POST /auth/password`, which
//! clears the flag, and the original page is then served.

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
    std::fs::write(site.join("private/change-password"), b"CHANGE PASSWORD").unwrap();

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

    // Alice must change her password before anything else; Bob is a normal
    // user. Both carry the role the protected route requires. The password is
    // piped in, the way the deploy does, because `--password <pw>` is removed.
    for (name, must_change) in [("alice", true), ("bob", false)] {
        let mut cmd = Command::new(binary("m6-auth-cli"));
        cmd.arg(site.join("configs/m6-auth.conf"))
            .args(["user", "add", name, "--role", "admins", "--password-stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if must_change {
            cmd.arg("--must-change-password");
        }
        let mut child = cmd.spawn().expect("spawn m6-auth-cli user add");
        child
            .stdin
            .take()
            .expect("the stdin pipe")
            .write_all(b"right\n")
            .expect("write the password");
        let out = child.wait_with_output().expect("run m6-auth-cli user add");
        assert!(
            out.status.success(),
            "seed user {name} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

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
path    = "/change-password"
backend = "m6-file"
require = "password-change"

[[route]]
path    = "/auth/login"
backend = "m6-auth"

[[route]]
path    = "/auth/password"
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

[[route]]
path = "/change-password"
handler = "files"
root = "private/change-password"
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

/// Log in as `name` over the form path and return the session cookie.
fn login(srv: &Server, tls: &Arc<rustls::ClientConfig>, name: &str) -> String {
    let resp = request(
        srv.port,
        tls,
        "POST",
        "/auth/login",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(&format!(
            "username={name}&password=right&next=/private/secret.txt"
        )),
    );
    assert_eq!(resp.status, 302, "login failed\n{}", resp.headers);
    resp.cookie_value("session")
        .expect("login set a session cookie")
}

// ─── Tests ────────────────────────────────────────────────────────────────────

/// A must-change user asking for a protected page is sent to the change page
/// with `next`, not served the page and not asked to log in again.
#[test]
fn a_must_change_user_is_sent_to_the_change_page() {
    let srv = start_server();
    let tls = srv.tls();
    let session = login(&srv, &tls, "alice");

    let resp = request(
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
        resp.status, 302,
        "the edge must redirect to the change page\n{}",
        resp.headers
    );
    assert_eq!(
        resp.header_value("Location").as_deref(),
        Some("/change-password?next=/private/secret.txt"),
        "the edge must name the change page with next\n{}",
        resp.headers
    );
}

/// The same session reaches the change page itself, because that route's
/// requirement is `password-change`.
#[test]
fn a_must_change_user_reaches_the_change_page() {
    let srv = start_server();
    let tls = srv.tls();
    let session = login(&srv, &tls, "alice");

    let resp = request(
        srv.port,
        &tls,
        "GET",
        "/change-password",
        &[
            ("Accept", "text/html"),
            ("Cookie", &format!("session={session}")),
        ],
        None,
    );
    assert_eq!(
        resp.status, 200,
        "the change page must be served to a must-change session\n{}",
        resp.headers
    );
}

/// After the change clears the flag, the protected page is served to the new
/// session.
#[test]
fn after_the_change_the_protected_page_is_served() {
    let srv = start_server();
    let tls = srv.tls();
    let session = login(&srv, &tls, "alice");

    let change = request(
        srv.port,
        &tls,
        "POST",
        "/auth/password",
        &[
            ("Content-Type", "application/x-www-form-urlencoded"),
            ("Cookie", &format!("session={session}")),
        ],
        Some("current_password=right&new_password=new_pass_123&new_password_confirm=new_pass_123&next=/private/secret.txt"),
    );
    assert_eq!(change.status, 302, "the change failed\n{}", change.headers);
    assert_eq!(
        change.header_value("Location").as_deref(),
        Some("/private/secret.txt"),
        "the change should return to next\n{}",
        change.headers
    );
    let new_session = change.cookie_value("session").expect("a new session");

    let resp = request(
        srv.port,
        &tls,
        "GET",
        "/private/secret.txt",
        &[
            ("Accept", "text/html"),
            ("Cookie", &format!("session={new_session}")),
        ],
        None,
    );
    assert_eq!(
        resp.status, 200,
        "the protected page must be served after the change\n{}",
        resp.headers
    );
}

/// No session on the change page is the ordinary no-credential case: the
/// browser is sent to the login page.
#[test]
fn no_session_on_the_change_page_redirects_to_login() {
    let srv = start_server();
    let tls = srv.tls();

    let resp = request(
        srv.port,
        &tls,
        "GET",
        "/change-password",
        &[("Accept", "text/html")],
        None,
    );
    assert_eq!(
        resp.status, 302,
        "no session on the change page must redirect\n{}",
        resp.headers
    );
    assert_eq!(
        resp.header_value("Location").as_deref(),
        Some("/login?next=/change-password"),
        "the edge must send a credentialless browser to the login page\n{}",
        resp.headers
    );
}

/// An API caller (no `text/html`) gets the distinguishable 403, not a
/// redirect.
#[test]
fn an_api_caller_gets_403_password_change_required() {
    let srv = start_server();
    let tls = srv.tls();
    let session = login(&srv, &tls, "alice");

    let resp = request(
        srv.port,
        &tls,
        "GET",
        "/private/secret.txt",
        &[("Cookie", &format!("session={session}"))],
        None,
    );
    assert_eq!(
        resp.status, 403,
        "an API caller must get 403\n{}",
        resp.headers
    );
}

/// A user without the flag is served the protected page as before.
#[test]
fn a_normal_user_is_unaffected() {
    let srv = start_server();
    let tls = srv.tls();
    let session = login(&srv, &tls, "bob");

    let resp = request(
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
        resp.status, 200,
        "a normal user must be served\n{}",
        resp.headers
    );
}

/// A state-changing request to a protected route is refused 403 when it is
/// cross-site, before the auth check: `Sec-Fetch-Site: cross-site` or an
/// `Origin` naming another host. A client that sends neither header reaches the
/// auth gate, keeping old clients working.
#[test]
fn a_cross_site_post_to_a_protected_route_is_refused() {
    let srv = start_server();
    let tls = srv.tls();

    let cross_origin = request(
        srv.port,
        &tls,
        "POST",
        "/private/secret.txt",
        &[("Origin", "https://evil.example")],
        Some("x=1"),
    );
    assert_eq!(
        cross_origin.status, 403,
        "an Origin naming another host must be refused\n{}",
        cross_origin.headers
    );

    let cross_fetch = request(
        srv.port,
        &tls,
        "POST",
        "/private/secret.txt",
        &[("Sec-Fetch-Site", "cross-site")],
        Some("x=1"),
    );
    assert_eq!(
        cross_fetch.status, 403,
        "Sec-Fetch-Site cross-site must be refused\n{}",
        cross_fetch.headers
    );

    // No headers: the request reaches the auth gate, which answers 401 for a
    // missing credential (this is not a browser request).
    let plain = request(
        srv.port,
        &tls,
        "POST",
        "/private/secret.txt",
        &[],
        Some("x=1"),
    );
    assert_eq!(
        plain.status, 401,
        "a client with neither header must reach the auth gate\n{}",
        plain.headers
    );
}
