//! The `[routes]` configuration: a configurable prefix and login page.
//!
//! Every route path, every login redirect and the refresh cookie `Path` were
//! fixed in code. These tests pin the configured values: with a custom prefix
//! and login page, the configured paths answer and the fixed paths 404, the
//! login and refresh redirects name the configured login page, and the refresh
//! cookie is scoped to the configured prefix. The invalid-value tests pin the
//! start refusal that stops a path a browser would not send.

#![allow(
    clippy::disallowed_methods,
    reason = "test code: blocking clients and processes drive the service from outside"
)]

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;

use m6_core::testkit::{binary, read_response, wait, Service, RESPONSE_BOUND};

const ISSUER: &str = "test.example.com";

struct TestEnv {
    _temp: tempfile::TempDir,
    site_dir: PathBuf,
    config_path: PathBuf,
    socket_path: PathBuf,
    _key_dir: tempfile::TempDir,
}

fn generate_test_rsa_keys() -> (String, String) {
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

/// Build a test environment whose config carries the given `[routes]` section
/// text. An empty string gives the defaults.
fn setup_test_env(id: &str, routes_section: &str) -> TestEnv {
    let temp = tempfile::Builder::new()
        .prefix("auth-")
        .tempdir_in(m6_core::testkit::socket_scratch_root())
        .unwrap();
    let key_dir = tempfile::Builder::new()
        .prefix("auth-")
        .tempdir_in(m6_core::testkit::socket_scratch_root())
        .unwrap();

    let site_dir = temp.path().to_path_buf();
    let config_path = site_dir.join("m6-auth-test.conf");

    let (private_pem, public_pem) = generate_test_rsa_keys();
    let private_key_path = key_dir.path().join("auth.pem");
    let public_key_path = key_dir.path().join("auth.pub");
    std::fs::write(&private_key_path, &private_pem).unwrap();
    std::fs::write(&public_key_path, &public_pem).unwrap();

    let db_path = site_dir.join("data/auth.db");
    let config = format!(
        r#"[storage]
path = "{db}"

[tokens]
access_ttl  = 900
refresh_ttl = 2592000
issuer      = "{issuer}"

[keys]
private_key = "{private_key}"
public_key  = "{public_key}"

{routes}"#,
        db = db_path.display(),
        issuer = ISSUER,
        private_key = private_key_path.display(),
        public_key = public_key_path.display(),
        routes = routes_section,
    );
    std::fs::write(&config_path, &config).unwrap();

    std::fs::create_dir_all(site_dir.join("data")).unwrap();
    std::fs::write(site_dir.join("site.toml"), "").unwrap();

    let socket_path = temp.path().join(format!("{id}.sock"));

    TestEnv {
        _temp: temp,
        site_dir,
        config_path,
        socket_path,
        _key_dir: key_dir,
    }
}

fn spawn_server(env: &TestEnv) -> Service {
    let mut svc = Service::spawn(
        "m6-auth-server",
        Command::new(binary("m6-auth-server"))
            .arg(&env.site_dir)
            .arg(&env.config_path)
            .env("M6_SOCKET_OVERRIDE", &env.socket_path),
    );
    wait_until_serving(&mut svc, &env.socket_path);
    svc
}

fn wait_until_serving(svc: &mut Service, socket: &Path) {
    svc.wait_for_path(socket, m6_core::testkit::STARTUP_BOUND);
    svc.wait_for_started(m6_core::testkit::STARTUP_BOUND);
    assert!(
        wait::for_unix(socket, m6_core::testkit::STARTUP_BOUND),
        "m6-auth-server created {} but never accepted a connection\n--- output ---\n{}",
        socket.display(),
        svc.output()
    );
}

/// Spawn `m6-auth-server` expecting it to refuse `what` at start, and return
/// its output. The service must exit 2 within the startup bound.
fn start_failure(env: &TestEnv, what: &str) -> String {
    let mut svc = Service::spawn(
        "m6-auth-server",
        Command::new(binary("m6-auth-server"))
            .arg(&env.site_dir)
            .arg(&env.config_path)
            .env("M6_SOCKET_OVERRIDE", &env.socket_path),
    );
    let status = svc
        .wait_for_exit(std::time::Instant::now() + m6_core::testkit::STARTUP_BOUND)
        .unwrap_or_else(|| {
            panic!(
                "m6-auth-server did not stop for {what}\n--- output ---\n{}",
                svc.output()
            )
        });
    assert_eq!(
        status.code(),
        Some(2),
        "m6-auth-server should exit 2 for {what}\n--- output ---\n{}",
        svc.output()
    );
    svc.output()
}

fn seed_user(site_dir: &Path, username: &str, password: &str) {
    let db_path = site_dir.join("data/auth.db");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let db = m6_auth::Db::open(&db_path).expect("open db");
    db.user_create_with_cost(username, password, &["user"], 4)
        .expect("create user");
}

fn request_with_body(method: &str, path: &str, content_type: &str, body: &str) -> String {
    format!(
        "{} {} HTTP/1.1\r\nHost: localhost\r\nContent-Type: {}\r\nContent-Length: {}\r\n\r\n{}",
        method,
        path,
        content_type,
        body.len(),
        body
    )
}

fn http_request(svc: &mut Service, socket_path: &Path, request: &str) -> String {
    let mut stream = UnixStream::connect(socket_path)
        .unwrap_or_else(|e| panic!("connect {:?}: {}", socket_path, e));
    stream.write_all(request.as_bytes()).unwrap();
    let method = request.split(' ').next().unwrap_or("");
    let resp = read_response(svc, stream, method, RESPONSE_BOUND).unwrap_or_else(|e| panic!("{e}"));
    String::from_utf8_lossy(&resp).into_owned()
}

fn parse_status(resp: &str) -> u16 {
    resp.split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn get_header<'a>(resp: &'a str, name: &str) -> Option<&'a str> {
    let name_lower = name.to_ascii_lowercase();
    for line in resp.lines() {
        if let Some(colon) = line.find(':') {
            let k = line[..colon].trim().to_ascii_lowercase();
            if k == name_lower {
                return Some(line[colon + 1..].trim());
            }
        }
    }
    None
}

fn get_all_headers<'a>(resp: &'a str, name: &str) -> Vec<&'a str> {
    let name_lower = name.to_ascii_lowercase();
    let mut result = Vec::new();
    for line in resp.lines() {
        if let Some(colon) = line.find(':') {
            let k = line[..colon].trim().to_ascii_lowercase();
            if k == name_lower {
                result.push(line[colon + 1..].trim());
            }
        }
    }
    result
}

const CUSTOM_ROUTES: &str = r#"[routes]
prefix     = "/members"
login_page = "/members/sign-in"
"#;

// ─── Tests ────────────────────────────────────────────────────────────────────

/// With a custom prefix, the configured paths answer and the fixed `/auth/*`
/// paths 404.
#[test]
fn configured_prefix_routes_answer_and_the_fixed_prefix_404s() {
    let env = setup_test_env("cfg-prefix", CUSTOM_ROUTES);
    seed_user(&env.site_dir, "alice", "correct_pass");
    let mut guard = spawn_server(&env);

    let body = r#"{"username":"alice","password":"correct_pass"}"#;
    let resp = http_request(
        &mut guard,
        &env.socket_path,
        &request_with_body("POST", "/members/login", "application/json", body),
    );
    assert_eq!(
        parse_status(&resp),
        200,
        "configured login should answer\n{}",
        resp
    );

    let stale = http_request(
        &mut guard,
        &env.socket_path,
        &request_with_body("POST", "/auth/login", "application/json", body),
    );
    assert_eq!(
        parse_status(&stale),
        404,
        "the fixed /auth/login should no longer match\n{}",
        stale
    );
}

/// A failed form login redirects to the configured login page.
#[test]
fn failed_login_redirects_to_the_configured_login_page() {
    let env = setup_test_env("cfg-login-page", CUSTOM_ROUTES);
    seed_user(&env.site_dir, "alice", "correct_pass");
    let mut guard = spawn_server(&env);

    let resp = http_request(
        &mut guard,
        &env.socket_path,
        &request_with_body(
            "POST",
            "/members/login",
            "application/x-www-form-urlencoded",
            "username=alice&password=wrong&next=/dashboard",
        ),
    );
    assert_eq!(parse_status(&resp), 302, "expected 302\n{}", resp);
    let location = get_header(&resp, "Location").unwrap_or("");
    assert!(
        location.starts_with("/members/sign-in?error=invalid&next="),
        "expected redirect to the configured login page, got: {}",
        location
    );
}

/// A failed browser refresh redirects to the configured login page.
#[test]
fn failed_refresh_redirects_to_the_configured_login_page() {
    let env = setup_test_env("cfg-refresh-page", CUSTOM_ROUTES);
    let mut guard = spawn_server(&env);

    let req = "POST /members/refresh HTTP/1.1\r\nHost: localhost\r\nCookie: refresh=bogus_invalid_token\r\nContent-Length: 0\r\n\r\n";
    let resp = http_request(&mut guard, &env.socket_path, req);
    assert_eq!(parse_status(&resp), 302, "expected 302\n{}", resp);
    let location = get_header(&resp, "Location").unwrap_or("");
    assert_eq!(
        location, "/members/sign-in",
        "expected redirect to the configured login page, got: {}",
        location
    );
}

/// The refresh cookie is scoped to the configured prefix on login and logout.
#[test]
fn refresh_cookie_path_uses_the_configured_prefix() {
    let env = setup_test_env("cfg-cookie", CUSTOM_ROUTES);
    seed_user(&env.site_dir, "alice", "correct_pass");
    let mut guard = spawn_server(&env);

    let login = http_request(
        &mut guard,
        &env.socket_path,
        &request_with_body(
            "POST",
            "/members/login",
            "application/x-www-form-urlencoded",
            "username=alice&password=correct_pass",
        ),
    );
    assert_eq!(parse_status(&login), 302, "expected 302\n{}", login);
    // `Path=/members` (the prefix, not `/members/refresh`) so a browser sends
    // the cookie to `/members/logout` too.
    let cookies = get_all_headers(&login, "Set-Cookie");
    let has_refresh = cookies.iter().any(|c| {
        c.starts_with("refresh=") && c.contains("HttpOnly") && c.contains("Path=/members")
    });
    assert!(
        has_refresh,
        "missing refresh cookie with Path=/members\ncookies: {:?}",
        cookies
    );

    let logout = http_request(
        &mut guard,
        &env.socket_path,
        "POST /members/logout HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
    );
    assert_eq!(parse_status(&logout), 302, "expected 302\n{}", logout);
    let clear = get_all_headers(&logout, "Set-Cookie");
    let clears_refresh = clear.iter().any(|c| {
        c.starts_with("refresh=") && c.contains("Path=/members") && c.contains("Max-Age=0")
    });
    assert!(
        clears_refresh,
        "missing clear refresh cookie with Path=/members\ncookies: {:?}",
        clear
    );
}

/// A prefix that is not a leading-slash path stops the start and names the
/// setting.
#[test]
fn invalid_prefixes_stop_the_start_and_name_the_setting() {
    for (prefix, what) in [
        ("members", "no leading slash"),
        ("/members/", "a trailing slash"),
        ("/mem?bers", "a query mark"),
        ("/mem#bers", "a fragment mark"),
        ("/mem\tbers", "a control character"),
    ] {
        let routes = format!("[routes]\nprefix = {prefix:?}\n");
        let env = setup_test_env("cfg-bad-prefix", &routes);
        let output = start_failure(&env, what);
        assert!(
            output.contains("[routes] prefix"),
            "the error should name [routes] prefix for {what}\n--- output ---\n{}",
            output
        );
    }
}

/// A login page that is not a leading-slash path stops the start and names the
/// setting.
#[test]
fn invalid_login_pages_stop_the_start_and_name_the_setting() {
    for (login_page, what) in [
        ("sign-in", "no leading slash"),
        ("/sign-in/", "a trailing slash"),
        ("/sign-in?x", "a query mark"),
        ("/sign-in#x", "a fragment mark"),
        ("/sign\tin", "a control character"),
    ] {
        let routes = format!("[routes]\nlogin_page = {login_page:?}\n");
        let env = setup_test_env("cfg-bad-page", &routes);
        let output = start_failure(&env, what);
        assert!(
            output.contains("[routes] login_page"),
            "the error should name [routes] login_page for {what}\n--- output ---\n{}",
            output
        );
    }
}
