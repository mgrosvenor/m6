#![allow(
    clippy::disallowed_methods,
    reason = "test code: threads, sleeps and blocking clients drive the service from outside"
)]

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use m6_core::testkit::{
    assert_app_lifecycle, binary, read_response, spawn_instances, wait, Service, RESPONSE_BOUND,
};

// ─── Test fixtures ────────────────────────────────────────────────────────────

/// Generate an RSA key pair (2048-bit) for testing.
/// Returns (private_pem, public_pem).
fn generate_test_rsa_keys() -> (String, String) {
    use std::process::Command;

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

struct TestEnv {
    _temp: tempfile::TempDir,
    site_dir: PathBuf,
    config_path: PathBuf,
    socket_path: PathBuf,
    _key_dir: tempfile::TempDir,
}

fn setup_test_env(id: &str) -> TestEnv {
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

    // Generate keys
    let (private_pem, public_pem) = generate_test_rsa_keys();
    let private_key_path = key_dir.path().join("auth.pem");
    let public_key_path = key_dir.path().join("auth.pub");
    std::fs::write(&private_key_path, &private_pem).unwrap();
    std::fs::write(&public_key_path, &public_pem).unwrap();

    // Write config
    let db_path = site_dir.join("data/auth.db").display().to_string();
    let config = format!(
        r#"[storage]
path = "{}"

[tokens]
access_ttl  = 900
refresh_ttl = 2592000
issuer      = "test.example.com"

[keys]
private_key = "{}"
public_key  = "{}"
"#,
        db_path,
        private_key_path.display(),
        public_key_path.display(),
    );
    std::fs::write(&config_path, &config).unwrap();

    // Create data directory
    std::fs::create_dir_all(site_dir.join("data")).unwrap();
    std::fs::write(site_dir.join("site.toml"), "").unwrap();

    // The socket lives in this test's own temp directory, not a shared one.
    // It used to be `$TMPDIR/m6-test-sockets/<id>.sock`, a fixed path per test
    // that setup deleted before spawning, so two runs at once meant a test
    // unlinking a socket another live server was serving on.
    let socket_path = temp.path().join(format!("{id}.sock"));

    TestEnv {
        _temp: temp,
        site_dir,
        config_path,
        socket_path,
        _key_dir: key_dir,
    }
}

/// Spawn `m6-auth-server` and wait until it accepts a connection.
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

/// Wait until `svc` has created `socket` and accepts a connection on it.
///
/// Readiness is a successful connect, not an existing path: `bind` creates the
/// socket file and `listen` comes after, so the file appearing proves nothing.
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
/// its output.
///
/// The service must exit 2 within 10 s. A service still running is the failure
/// this panics on, before any caller's message assertion can hide it.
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

/// Create a test user via the database before the server starts.
/// Returns the db path so we can pre-seed it.
///
/// Cost 4 is bcrypt's lowest: a fixture needs a user, not production's round
/// count, and an unoptimised cost-12 hash costs seconds per test.
fn seed_user(site_dir: &Path, username: &str, password: &str) {
    let db_path = site_dir.join("data/auth.db");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let db = m6_auth::Db::open(&db_path).expect("open db");
    db.user_create_with_cost(username, password, &["user"], 4)
        .expect("create user");
}

/// Hold the database's write lock until the connection is dropped or the
/// transaction is committed. `BEGIN IMMEDIATE` takes the lock at the begin, so
/// a caller that has returned from here holds it.
fn hold_write_lock(db_path: &Path) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(db_path).expect("open the lock connection");
    conn.busy_timeout(Duration::from_secs(1))
        .expect("set the lock connection's timeout");
    conn.execute_batch("BEGIN IMMEDIATE")
        .expect("take the database's write lock");
    conn
}

/// Send a raw HTTP request over a Unix socket and return the full response bytes.
fn http_request(svc: &mut Service, socket_path: &Path, request: &str) -> String {
    http_request_within(svc, socket_path, request, RESPONSE_BOUND)
}

/// Send one request and wait for its response, or for `svc` to exit.
///
/// The wait is [`m6_core::testkit::read_response`]: the response event or the
/// child's exit, with `RESPONSE_BOUND` as the safety net. `within` lets the two
/// tests that assert a prompt answer pass their own bound; the silent-service
/// test calls the testkit waiter directly to prove the bound itself fails.
fn http_request_within(
    svc: &mut Service,
    socket_path: &Path,
    request: &str,
    within: Duration,
) -> String {
    let mut stream = UnixStream::connect(socket_path)
        .unwrap_or_else(|e| panic!("connect {:?}: {}", socket_path, e));
    stream.write_all(request.as_bytes()).unwrap();
    // One response, not read-to-EOF: the connection stays open (RFC 9112 9.3).
    let method = request.split(' ').next().unwrap_or("");
    let resp = m6_core::testkit::read_response(svc, stream, method, within)
        .unwrap_or_else(|e| panic!("{e}"));
    String::from_utf8_lossy(&resp).into_owned()
}

/// The bytes of a request with a body, for a test that sends it on a
/// connection it keeps.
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

/// The JSON login request the locked-database tests send.
fn login_json_request(body: &str) -> String {
    request_with_body("POST", "/auth/login", "application/json", body)
}

fn http_request_with_body(
    svc: &mut Service,
    socket_path: &Path,
    method: &str,
    path: &str,
    content_type: &str,
    body: &str,
) -> String {
    http_request(
        svc,
        socket_path,
        &request_with_body(method, path, content_type, body),
    )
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

/// The JSON body of a response, for a test that reads a token out of it.
fn response_json(resp: &str) -> serde_json::Value {
    let start = resp.find("\r\n\r\n").map(|i| i + 4).unwrap_or(resp.len());
    serde_json::from_str(&resp[start..]).unwrap_or_else(|e| panic!("no JSON body: {e}\n{resp}"))
}

/// Mint an API token signed with the test's key pair, the same shape
/// `m6-auth-cli token create` writes.
fn mint_api_token(env: &TestEnv, user_id: &str, username: &str) -> String {
    let private = std::fs::read_to_string(env._key_dir.path().join("auth.pem")).expect("key");
    let public = std::fs::read_to_string(env._key_dir.path().join("auth.pub")).expect("pub");
    let engine = m6_auth::jwt::JwtEngine::new(
        &private,
        &public,
        "test.example.com".to_string(),
        "test.example.com".to_string(),
    )
    .expect("engine");
    let claims = m6_auth::jwt::AccessClaims {
        iss: "test.example.com".to_string(),
        aud: "test.example.com".to_string(),
        sub: user_id.to_string(),
        exp: m6_auth::jwt::now_secs() + 900,
        iat: m6_auth::jwt::now_secs(),
        jti: m6_auth::new_token_id(),
        username: username.to_string(),
        groups: vec![],
        roles: vec!["user".to_string()],
    };
    engine.encode_api(&claims).expect("encode")
}

// ─── Tests ────────────────────────────────────────────────────────────────────

/// Login form POST, valid credentials → 302, two HttpOnly cookies set with correct Path.
#[test]
fn t01_login_form_valid_credentials_302_cookies() {
    let env = setup_test_env("t01");
    seed_user(&env.site_dir, "alice", "correct_pass");
    let mut guard = spawn_server(&env);

    let body = "username=alice&password=correct_pass&next=/dashboard";
    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/x-www-form-urlencoded",
        body,
    );

    assert_eq!(parse_status(&resp), 302, "expected 302\n{}", resp);

    let location = get_header(&resp, "Location").unwrap_or("");
    assert_eq!(
        location, "/dashboard",
        "expected redirect to /dashboard, got {}",
        location
    );

    let cookies = get_all_headers(&resp, "Set-Cookie");
    assert!(
        cookies.len() >= 2,
        "expected 2 Set-Cookie headers, got {}",
        cookies.len()
    );

    let has_session = cookies
        .iter()
        .any(|c| c.starts_with("session=") && c.contains("HttpOnly") && c.contains("Path=/"));
    // `Path=/auth` (the prefix, not `/auth/refresh`) so a browser sends the
    // cookie to every route under the prefix, including `/auth/logout`.
    let has_refresh = cookies
        .iter()
        .any(|c| c.starts_with("refresh=") && c.contains("HttpOnly") && c.contains("Path=/auth"));
    assert!(
        has_session,
        "missing session cookie with HttpOnly and Path=/\ncookies: {:?}",
        cookies
    );
    assert!(
        has_refresh,
        "missing refresh cookie with HttpOnly and Path=/auth\ncookies: {:?}",
        cookies
    );
}

/// Login JSON, valid credentials → 200, JSON tokens, no cookies.
#[test]
fn t02_login_json_valid_credentials_200_no_cookies() {
    let env = setup_test_env("t02");
    seed_user(&env.site_dir, "bob", "pass123");
    let mut guard = spawn_server(&env);

    let body = r#"{"username":"bob","password":"pass123"}"#;
    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        body,
    );

    assert_eq!(parse_status(&resp), 200, "expected 200\n{}", resp);

    let cookies = get_all_headers(&resp, "Set-Cookie");
    assert!(
        cookies.is_empty(),
        "JSON login should not set cookies, got: {:?}",
        cookies
    );

    // Verify JSON body
    let body_start = resp.find("\r\n\r\n").map(|i| i + 4).unwrap_or(resp.len());
    let json_body: serde_json::Value =
        serde_json::from_str(&resp[body_start..]).expect("valid JSON");
    assert!(
        json_body["access_token"].is_string(),
        "missing access_token"
    );
    assert!(
        json_body["refresh_token"].is_string(),
        "missing refresh_token"
    );
    assert!(json_body["expires_in"].is_number(), "missing expires_in");
}

/// Login: wrong password → 302 to login error page (form) / 401 (JSON).
#[test]
fn t03_login_form_wrong_password_302_error() {
    let env = setup_test_env("t03");
    seed_user(&env.site_dir, "carol", "right_pass");
    let mut guard = spawn_server(&env);

    let body = "username=carol&password=wrong_pass";
    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/x-www-form-urlencoded",
        body,
    );

    assert_eq!(parse_status(&resp), 302, "expected 302\n{}", resp);
    let location = get_header(&resp, "Location").unwrap_or("");
    assert!(
        location.contains("/login") && location.contains("error=invalid"),
        "expected redirect to login error, got: {}",
        location
    );
}

#[test]
fn t03b_login_json_wrong_password_401() {
    let env = setup_test_env("t03b");
    seed_user(&env.site_dir, "dave", "right_pass");
    let mut guard = spawn_server(&env);

    let body = r#"{"username":"dave","password":"wrong_pass"}"#;
    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        body,
    );

    assert_eq!(parse_status(&resp), 401, "expected 401\n{}", resp);
}

/// Login: 6th attempt within 15 minutes → 429 with Retry-After.
///
/// The header must be a wait the client can act on, so it is checked against
/// the configured window rather than a literal. The block follows five
/// failures, so the window restarted at the fifth and almost all of it is
/// left. A header that ignores `window_secs` fails the half-window bound.
#[test]
fn t04_login_rate_limited_429() {
    const WINDOW_SECS: u64 = 900;
    let env = setup_test_env("t04");
    set_rate_limit(&env, 5, WINDOW_SECS);
    // One fresh account per attempt: the growing account lock ends a known
    // account on its first failure, so the per-IP budget is the limit this
    // test drives, and each failure verifies at the fixture's cost 4.
    seed_users(&env.site_dir, &["k0", "k1", "k2", "k3", "k4", "k5"]);
    let mut guard = spawn_server(&env);

    // First 5 attempts must fail with 401. A 429 here would mean the budget was
    // already spent, and returning early would skip the header check.
    for attempt in 0..5 {
        let body = format!(r#"{{"username":"k{attempt}","password":"bad"}}"#);
        let resp = http_request_with_body(
            &mut guard,
            &env.socket_path,
            "POST",
            "/auth/login",
            "application/json",
            &body,
        );
        assert_eq!(
            parse_status(&resp),
            401,
            "failure {} of 5 must not be throttled\n{}",
            attempt + 1,
            resp
        );
    }

    // 6th attempt must be 429
    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        r#"{"username":"k5","password":"bad"}"#,
    );
    assert_eq!(
        parse_status(&resp),
        429,
        "6th attempt should be rate-limited\n{}",
        resp
    );
    retry_after_secs(&resp, WINDOW_SECS);
}

/// The header follows `window_secs`, so two configurations answer differently.
///
/// Each server is driven to a block with the same five failures. A hard-coded
/// 60 fails the half-window bound at 120 seconds, where 60 is not greater than
/// 60, and again at 900. The two answers would also be equal.
#[test]
fn t04b_retry_after_follows_the_configured_window() {
    let mut answered = Vec::new();
    for window_secs in [120u64, 900u64] {
        let env = setup_test_env(&format!("t04b-{window_secs}"));
        set_rate_limit(&env, 5, window_secs);
        seed_users(&env.site_dir, &["k0", "k1", "k2", "k3", "k4", "k5"]);
        let mut guard = spawn_server(&env);

        for attempt in 0..5 {
            let body = format!(r#"{{"username":"k{attempt}","password":"bad"}}"#);
            let resp = http_request_with_body(
                &mut guard,
                &env.socket_path,
                "POST",
                "/auth/login",
                "application/json",
                &body,
            );
            assert_eq!(
                parse_status(&resp),
                401,
                "failure {} of 5 with window_secs {window_secs} must not be throttled\n{}",
                attempt + 1,
                resp
            );
        }
        let resp = http_request_with_body(
            &mut guard,
            &env.socket_path,
            "POST",
            "/auth/login",
            "application/json",
            r#"{"username":"k5","password":"bad"}"#,
        );
        assert_eq!(
            parse_status(&resp),
            429,
            "the 6th attempt with window_secs {window_secs} should be rate-limited\n{}",
            resp
        );
        answered.push(retry_after_secs(&resp, window_secs));
    }
    assert!(
        answered[0] < answered[1],
        "Retry-After did not follow window_secs: 120s answered {}, 900s answered {}",
        answered[0],
        answered[1]
    );
}

/// Parse the `Retry-After` on a blocked login and check what a client can do
/// with it.
///
/// The block follows five failures, so the window restarted at the fifth and
/// nearly all of it remains. A value at or below half of `window_secs` means
/// the header is not derived from the configured window. A value above
/// `window_secs` would overstate the wait beyond the whole window, and zero
/// would invite an immediate retry.
fn retry_after_secs(resp: &str, window_secs: u64) -> u64 {
    let raw = get_header(resp, "Retry-After")
        .unwrap_or_else(|| panic!("a blocked login must carry Retry-After\n{resp}"));
    let secs: u64 = raw
        .parse()
        .unwrap_or_else(|_| panic!("Retry-After must be whole seconds, got {raw:?}\n{resp}"));
    assert!(
        secs >= 1,
        "Retry-After must name a positive wait, got {secs}\n{resp}"
    );
    assert!(
        secs <= window_secs,
        "Retry-After {secs} exceeds window_secs {window_secs}\n{resp}"
    );
    assert!(
        secs > window_secs / 2,
        "Retry-After {secs} is not close to window_secs {window_secs}, so it is not derived from it\n{resp}"
    );
    secs
}

/// Append a `[rate_limit]` table to the test config.
///
/// Call it before `spawn_server`. `setup_test_env` writes no `[rate_limit]`
/// table, so appending one is valid TOML and the server reads it at start.
fn set_rate_limit(env: &TestEnv, max_attempts: u32, window_secs: u64) {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&env.config_path)
        .expect("open the test config for appending");
    writeln!(
        file,
        "\n[rate_limit]\nmax_attempts = {max_attempts}\nwindow_secs = {window_secs}"
    )
    .expect("append the rate limit table");
}

/// [`set_rate_limit`] with the service's default window.
fn limit_failures_to(env: &TestEnv, n: u32) {
    set_rate_limit(env, n, 900);
}

/// Append a `[rate_limit]` table with the per-IP budget raised and the account
/// delay set, so the account lock is the limit the test drives.
fn set_account_delay(env: &TestEnv, initial_secs: u64, max_secs: u64) {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&env.config_path)
        .expect("open the test config for appending");
    writeln!(
        file,
        "\n[rate_limit]\nmax_attempts = 100\nwindow_secs = 900\naccount_delay_initial_secs = {initial_secs}\naccount_delay_max_secs = {max_secs}"
    )
    .expect("append the rate limit and account delay keys");
}

/// Send one wrong JSON login for `username` carrying the extra header lines in
/// `forwarded`, and return its status. `forwarded` is each header line ending in
/// `\r\n`, or an empty string for none. Each call should name a fresh account:
/// the growing account lock ends a known account on its first failure, so a
/// per-IP test drives a different username per attempt.
fn failed_login(svc: &mut Service, socket: &Path, forwarded: &str, username: &str) -> u16 {
    let body = format!(r#"{{"username":"{username}","password":"bad"}}"#);
    let req = format!(
        "POST /auth/login HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\n\r\n{}",
        forwarded,
        body.len(),
        body,
    );
    let resp = http_request(svc, socket, &req);
    parse_status(&resp)
}

/// Seed a list of users at the test's cost-4 hash, so a test that must fail
/// against a fresh account per attempt pays the fixture's cheap verify rather
/// than a cost-12 dummy one.
fn seed_users(site_dir: &Path, names: &[&str]) {
    for name in names {
        seed_user(site_dir, name, "right");
    }
}

/// Each forwarded address is its own rate-limit bucket.
///
/// Two failures from `192.0.2.10` use that address's budget and the third is
/// blocked. A second `X-Forwarded-For` address is not blocked. `X-Real-IP` is
/// read when `X-Forwarded-For` is absent, and `X-Forwarded-For` wins when both
/// are present.
#[test]
fn forwarded_addresses_select_the_rate_limit_bucket() {
    let env = setup_test_env("rate-limit-bucket");
    limit_failures_to(&env, 2);
    seed_users(
        &env.site_dir,
        &["m0", "m1", "m2", "m3", "m4", "m5", "m6", "m7"],
    );
    let mut guard = spawn_server(&env);
    let socket = &env.socket_path;

    assert_eq!(
        failed_login(&mut guard, socket, "X-Forwarded-For: 192.0.2.10\r\n", "m0"),
        401,
        "X-Forwarded-For: 192.0.2.10, first failure, expected 401"
    );
    assert_eq!(
        failed_login(&mut guard, socket, "X-Forwarded-For: 192.0.2.10\r\n", "m1"),
        401,
        "X-Forwarded-For: 192.0.2.10, second failure, expected 401"
    );
    assert_eq!(
        failed_login(&mut guard, socket, "X-Forwarded-For: 192.0.2.10\r\n", "m2"),
        429,
        "X-Forwarded-For: 192.0.2.10, third failure, expected 429"
    );
    assert_eq!(
        failed_login(&mut guard, socket, "X-Forwarded-For: 192.0.2.11\r\n", "m3"),
        401,
        "X-Forwarded-For: 192.0.2.11, a second address is not blocked, expected 401"
    );

    assert_eq!(
        failed_login(&mut guard, socket, "X-Real-IP: 192.0.2.12\r\n", "m4"),
        401,
        "X-Real-IP: 192.0.2.12, first failure, expected 401"
    );
    assert_eq!(
        failed_login(&mut guard, socket, "X-Real-IP: 192.0.2.12\r\n", "m5"),
        401,
        "X-Real-IP: 192.0.2.12, second failure, expected 401"
    );
    assert_eq!(
        failed_login(&mut guard, socket, "X-Real-IP: 192.0.2.12\r\n", "m6"),
        429,
        "X-Real-IP: 192.0.2.12, third failure, expected 429"
    );

    assert_eq!(
        failed_login(
            &mut guard,
            socket,
            "X-Forwarded-For: 192.0.2.11\r\nX-Real-IP: 192.0.2.10\r\n",
            "m7"
        ),
        401,
        "X-Forwarded-For wins over X-Real-IP: 192.0.2.11 is not blocked, expected 401"
    );
}

/// Callers that send neither header count against the one `unix` bucket.
///
/// Two failures with no forwarded header use the bucket and a third is
/// blocked. A forwarded address has its own bucket and is not blocked by them.
#[test]
fn requests_without_a_forwarded_address_share_one_bucket() {
    let env = setup_test_env("rate-limit-unix-bucket");
    limit_failures_to(&env, 2);
    seed_users(&env.site_dir, &["n0", "n1", "n2", "n3"]);
    let mut guard = spawn_server(&env);
    let socket = &env.socket_path;

    assert_eq!(
        failed_login(&mut guard, socket, "", "n0"),
        401,
        "no header, first failure, expected 401"
    );
    assert_eq!(
        failed_login(&mut guard, socket, "", "n1"),
        401,
        "no header, second failure, expected 401"
    );
    assert_eq!(
        failed_login(&mut guard, socket, "", "n2"),
        429,
        "no header, third failure, expected 429"
    );
    assert_eq!(
        failed_login(&mut guard, socket, "X-Forwarded-For: 192.0.2.20\r\n", "n3"),
        401,
        "X-Forwarded-For: 192.0.2.20, a forwarded address is not blocked by the unix bucket, expected 401"
    );
}

/// A restart forgets the failure counts, because the counts live in memory.
///
/// The 429 before the restart proves the address really was blocked, so the
/// 401 after it means the count was gone rather than never counted.
#[test]
fn a_restart_forgets_the_failure_counts() {
    let env = setup_test_env("rate-limit-restart");
    limit_failures_to(&env, 2);
    seed_users(&env.site_dir, &["r0", "r1", "r2", "r3"]);
    let mut svc = spawn_server(&env);
    let socket = &env.socket_path;

    assert_eq!(
        failed_login(&mut svc, socket, "X-Forwarded-For: 192.0.2.30\r\n", "r0"),
        401,
        "X-Forwarded-For: 192.0.2.30, first failure, expected 401"
    );
    assert_eq!(
        failed_login(&mut svc, socket, "X-Forwarded-For: 192.0.2.30\r\n", "r1"),
        401,
        "X-Forwarded-For: 192.0.2.30, second failure, expected 401"
    );
    assert_eq!(
        failed_login(&mut svc, socket, "X-Forwarded-For: 192.0.2.30\r\n", "r2"),
        429,
        "X-Forwarded-For: 192.0.2.30, third failure, expected 429"
    );

    assert!(
        svc.terminate(m6_core::testkit::STARTUP_BOUND).success(),
        "the service did not exit cleanly on SIGTERM\n--- output ---\n{}",
        svc.output()
    );

    let mut guard = spawn_server(&env);
    assert_eq!(
        failed_login(&mut guard, socket, "X-Forwarded-For: 192.0.2.30\r\n", "r3"),
        401,
        "X-Forwarded-For: 192.0.2.30, after restart, expected 401"
    );
}

/// A service that accepts the request and never answers fails at the bound,
/// rather than hanging the suite.
///
/// The child is a stand-in process because the subject is the wait, and a real
/// m6-auth-server does not hang on demand. The listener accepts and reads the
/// request, so the connection is live and silent, which is the case the old
/// fixed read deadline guessed at. The bound is shortened here so the proof
/// costs 200 ms; `http_request` uses the full [`RESPONSE_BOUND`].
#[test]
fn a_silent_service_fails_at_the_response_bound() {
    let env = setup_test_env("silent-service");
    let listener =
        std::os::unix::net::UnixListener::bind(&env.socket_path).expect("bind the silent listener");
    let server = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().expect("accept the request");
        let mut request = [0u8; 1024];
        let _ = std::io::Read::read(&mut conn, &mut request);
        std::thread::sleep(Duration::from_millis(500));
    });

    let mut svc = Service::spawn("silent-service", Command::new("sleep").arg("2"));
    let mut stream = UnixStream::connect(&env.socket_path).expect("connect the silent listener");
    stream
        .write_all(b"GET /auth/public-key HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .expect("send the request");
    let err = read_response(&mut svc, stream, "GET", Duration::from_millis(200))
        .expect_err("a silent service must not be waited for forever");
    assert!(
        err.contains("no response within"),
        "the wait must name the bound it passed: {err}"
    );
    server.join().expect("the silent listener thread");
}

/// Refresh: valid refresh cookie → 302, new session cookie.
#[test]
fn t05_refresh_valid_cookie_302_new_session() {
    let env = setup_test_env("t05");
    seed_user(&env.site_dir, "eve", "evepw");
    let mut guard = spawn_server(&env);

    // Login to get tokens
    let body = r#"{"username":"eve","password":"evepw"}"#;
    let login_resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        body,
    );
    assert_eq!(parse_status(&login_resp), 200);

    let body_start = login_resp
        .find("\r\n\r\n")
        .map(|i| i + 4)
        .unwrap_or(login_resp.len());
    let json: serde_json::Value = serde_json::from_str(&login_resp[body_start..]).unwrap();
    let refresh_token = json["refresh_token"].as_str().unwrap();

    // Use the refresh token via cookie
    let req = format!(
        "POST /auth/refresh HTTP/1.1\r\nHost: localhost\r\nCookie: refresh={}\r\nContent-Length: 0\r\n\r\n",
        refresh_token
    );
    let resp = http_request(&mut guard, &env.socket_path, &req);

    assert_eq!(
        parse_status(&resp),
        302,
        "expected 302 on refresh\n{}",
        resp
    );

    let cookies = get_all_headers(&resp, "Set-Cookie");
    let has_session = cookies
        .iter()
        .any(|c| c.starts_with("session=") && c.contains("HttpOnly"));
    assert!(
        has_session,
        "expected new session cookie after refresh\ncookies: {:?}",
        cookies
    );
}

/// Refresh: expired/invalid token → 302 /login.
#[test]
fn t06_refresh_invalid_token_302_login() {
    let env = setup_test_env("t06");
    let mut guard = spawn_server(&env);

    let req = "POST /auth/refresh HTTP/1.1\r\nHost: localhost\r\nCookie: refresh=bogus_invalid_token\r\nContent-Length: 0\r\n\r\n";
    let resp = http_request(&mut guard, &env.socket_path, req);

    assert_eq!(parse_status(&resp), 302, "expected 302\n{}", resp);
    let location = get_header(&resp, "Location").unwrap_or("");
    assert_eq!(
        location, "/login",
        "expected redirect to /login, got {}",
        location
    );
}

/// Logout: clears both cookies (Max-Age=0).
#[test]
fn t07_logout_clears_cookies() {
    let env = setup_test_env("t07");
    seed_user(&env.site_dir, "frank", "frankpw");
    let mut guard = spawn_server(&env);

    // Login via form to get cookies
    let body = "username=frank&password=frankpw";
    let login_resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/x-www-form-urlencoded",
        body,
    );
    assert_eq!(parse_status(&login_resp), 302);

    // Extract refresh cookie value
    let cookies = get_all_headers(&login_resp, "Set-Cookie");
    let refresh_cookie = cookies
        .iter()
        .find(|c| c.starts_with("refresh="))
        .map(|c| {
            let token_part = c.split(';').next().unwrap_or("");
            token_part.trim_start_matches("refresh=").to_string()
        })
        .unwrap_or_default();

    // Logout
    let req = format!(
        "POST /auth/logout HTTP/1.1\r\nHost: localhost\r\nCookie: refresh={}\r\nContent-Length: 0\r\n\r\n",
        refresh_cookie
    );
    let logout_resp = http_request(&mut guard, &env.socket_path, &req);
    assert_eq!(
        parse_status(&logout_resp),
        302,
        "expected 302 on logout\n{}",
        logout_resp
    );

    let logout_cookies = get_all_headers(&logout_resp, "Set-Cookie");
    let session_cleared = logout_cookies
        .iter()
        .any(|c| c.contains("session=") && c.contains("Max-Age=0"));
    let refresh_cleared = logout_cookies
        .iter()
        .any(|c| c.contains("refresh=") && c.contains("Max-Age=0"));
    assert!(
        session_cleared,
        "session cookie not cleared (Max-Age=0)\ncookies: {:?}",
        logout_cookies
    );
    assert!(
        refresh_cleared,
        "refresh cookie not cleared (Max-Age=0)\ncookies: {:?}",
        logout_cookies
    );
}

/// Public key endpoint returns valid PEM.
#[test]
fn t08_public_key_returns_pem() {
    let env = setup_test_env("t08");
    let mut guard = spawn_server(&env);

    let req = "GET /auth/public-key HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let resp = http_request(&mut guard, &env.socket_path, req);

    assert_eq!(parse_status(&resp), 200, "expected 200\n{}", resp);
    assert!(
        resp.contains("BEGIN PUBLIC KEY") || resp.contains("BEGIN RSA PUBLIC KEY"),
        "expected PEM public key in response\n{}",
        resp
    );
}

/// JWT signature verifiable with returned public key.
#[test]
fn t09_jwt_verifiable_with_public_key() {
    let env = setup_test_env("t09");
    seed_user(&env.site_dir, "grace", "gracepw");
    let mut guard = spawn_server(&env);

    // Get access token
    let body = r#"{"username":"grace","password":"gracepw"}"#;
    let login_resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        body,
    );
    assert_eq!(parse_status(&login_resp), 200);

    let body_start = login_resp
        .find("\r\n\r\n")
        .map(|i| i + 4)
        .unwrap_or(login_resp.len());
    let json: serde_json::Value = serde_json::from_str(&login_resp[body_start..]).unwrap();
    let access_token = json["access_token"].as_str().unwrap();

    // Get public key
    let req = "GET /auth/public-key HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let pk_resp = http_request(&mut guard, &env.socket_path, req);
    let pk_body_start = pk_resp
        .find("\r\n\r\n")
        .map(|i| i + 4)
        .unwrap_or(pk_resp.len());
    let public_pem = &pk_resp[pk_body_start..];

    // Verify the JWT using jsonwebtoken directly
    let decoding_key = jsonwebtoken::DecodingKey::from_rsa_pem(public_pem.as_bytes())
        .expect("parse public key from PEM");
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
    validation.set_issuer(&["test.example.com"]);
    // The config names no audience, so the issuer is the audience.
    validation.set_audience(&["test.example.com"]);

    let result =
        jsonwebtoken::decode::<serde_json::Value>(access_token, &decoding_key, &validation);
    assert!(
        result.is_ok(),
        "JWT verification failed: {:?}",
        result.err()
    );
}

/// `next` parameter with external URL → falls back to `/`.
#[test]
fn t10_next_external_url_falls_back_to_root() {
    let env = setup_test_env("t10");
    seed_user(&env.site_dir, "henry", "henrypw");
    let mut guard = spawn_server(&env);

    // Attempt to redirect to external URL
    let body = "username=henry&password=henrypw&next=https://evil.example.com/steal";
    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/x-www-form-urlencoded",
        body,
    );

    assert_eq!(parse_status(&resp), 302, "expected 302\n{}", resp);
    let location = get_header(&resp, "Location").unwrap_or("");
    assert_eq!(
        location, "/",
        "external URL should fall back to /, got: {}",
        location
    );
}

/// A browser logout revokes the refresh token. The refresh cookie's `Path` is
/// the prefix (not `<prefix>/refresh`), so a browser sends it to
/// `/auth/logout`, and the handler deletes the row it names.
#[test]
fn t11_browser_logout_revokes_the_refresh_token() {
    let env = setup_test_env("t11");
    seed_user(&env.site_dir, "irene", "irenepw");
    let mut guard = spawn_server(&env);

    let login = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/x-www-form-urlencoded",
        "username=irene&password=irenepw",
    );
    assert_eq!(parse_status(&login), 302, "login failed\n{login}");
    let refresh = get_all_headers(&login, "Set-Cookie")
        .iter()
        .find(|c| c.starts_with("refresh="))
        .map(|c| {
            c.split(';')
                .next()
                .unwrap_or("")
                .trim_start_matches("refresh=")
                .to_string()
        })
        .expect("login set a refresh cookie");

    let logout = http_request(
        &mut guard,
        &env.socket_path,
        &format!(
            "POST /auth/logout HTTP/1.1\r\nHost: localhost\r\nCookie: refresh={refresh}\r\nContent-Length: 0\r\n\r\n"
        ),
    );
    assert_eq!(parse_status(&logout), 302, "logout failed\n{logout}");

    // The revoked token is refused at the refresh route.
    let refresh_resp = http_request(
        &mut guard,
        &env.socket_path,
        &format!(
            "POST /auth/refresh HTTP/1.1\r\nHost: localhost\r\nCookie: refresh={refresh}\r\nContent-Length: 0\r\n\r\n"
        ),
    );
    assert_eq!(
        parse_status(&refresh_resp),
        302,
        "expected 302\n{refresh_resp}"
    );
    assert_eq!(
        get_header(&refresh_resp, "Location").unwrap_or(""),
        "/login",
        "a revoked refresh token must redirect to /login\n{refresh_resp}"
    );
}

/// The browser refresh is a GET: the edge redirects a browser whose session
/// expired but whose refresh cookie is still valid, and the route returns it
/// to `next` with a new session cookie.
#[test]
fn t12_refresh_get_returns_to_next_with_a_new_session() {
    let env = setup_test_env("t12");
    seed_user(&env.site_dir, "jules", "julespw");
    let mut guard = spawn_server(&env);

    let login = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        r#"{"username":"jules","password":"julespw"}"#,
    );
    assert_eq!(parse_status(&login), 200, "login failed\n{login}");
    let start = login.find("\r\n\r\n").map(|i| i + 4).unwrap_or(login.len());
    let json: serde_json::Value = serde_json::from_str(&login[start..]).unwrap();
    let refresh = json["refresh_token"]
        .as_str()
        .expect("refresh token")
        .to_string();

    let resp = http_request(
        &mut guard,
        &env.socket_path,
        &format!(
            "GET /auth/refresh?next=/dashboard HTTP/1.1\r\nHost: localhost\r\nCookie: refresh={refresh}\r\n\r\n"
        ),
    );
    assert_eq!(
        parse_status(&resp),
        302,
        "a GET refresh must answer 302, not 404\n{resp}"
    );
    assert_eq!(
        get_header(&resp, "Location").unwrap_or(""),
        "/dashboard",
        "the refresh must return to `next`\n{resp}"
    );
    let cookies = get_all_headers(&resp, "Set-Cookie");
    assert!(
        cookies
            .iter()
            .any(|c| c.starts_with("session=") && c.contains("HttpOnly")),
        "a GET refresh must set a new session cookie\n{resp}"
    );
}

/// A refresh with no `next` returns the browser to the page it came from: the
/// `Referer`, checked with the same same-origin predicate as `next`.
#[test]
fn t15_refresh_without_next_returns_to_the_referer() {
    let env = setup_test_env("t15");
    seed_user(&env.site_dir, "kim", "kimpw");
    let mut guard = spawn_server(&env);

    let login = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        r#"{"username":"kim","password":"kimpw"}"#,
    );
    assert_eq!(parse_status(&login), 200, "login failed\n{login}");
    let start = login.find("\r\n\r\n").map(|i| i + 4).unwrap_or(login.len());
    let json: serde_json::Value = serde_json::from_str(&login[start..]).unwrap();
    let refresh = json["refresh_token"]
        .as_str()
        .expect("refresh token")
        .to_string();

    let resp = http_request(
        &mut guard,
        &env.socket_path,
        &format!(
            "POST /auth/refresh HTTP/1.1\r\nHost: localhost\r\nCookie: refresh={refresh}\r\nReferer: /dashboard\r\nContent-Length: 0\r\n\r\n"
        ),
    );
    assert_eq!(parse_status(&resp), 302, "expected 302\n{resp}");
    assert_eq!(
        get_header(&resp, "Location").unwrap_or(""),
        "/dashboard",
        "a refresh without next must return to the Referer\n{resp}"
    );
}

/// A username can be an email address, and it logs in through the login route
/// like any other username.
#[test]
fn t16_email_username_can_log_in() {
    let env = setup_test_env("t16");
    seed_user(&env.site_dir, "matthew@example.com", "right");
    let mut guard = spawn_server(&env);

    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        r#"{"username":"matthew@example.com","password":"right"}"#,
    );
    assert_eq!(
        parse_status(&resp),
        200,
        "an email-address username must be able to log in\n{resp}"
    );
}

/// One wrong password locks the account for the delay, and a correct password
/// during the delay is refused exactly like a wrong one so the lock state is
/// not revealed.
#[test]
fn t13_account_lock_refuses_a_correct_password_during_the_delay() {
    let env = setup_test_env("t13");
    // Raise the per-IP budget so only the per-account lock decides, and set the
    // delay to a minute so the second attempt cannot race its expiry.
    set_account_delay(&env, 60, 60);
    seed_user(&env.site_dir, "alice", "right");
    let mut guard = spawn_server(&env);

    let wrong = r#"{"username":"alice","password":"bad"}"#;
    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        wrong,
    );
    assert_eq!(
        parse_status(&resp),
        401,
        "the first failure must be 401\n{resp}"
    );

    // The correct password is refused with the same body a wrong password
    // gets, so the lock is invisible.
    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        r#"{"username":"alice","password":"right"}"#,
    );
    assert_eq!(
        parse_status(&resp),
        401,
        "the locked account must be refused\n{resp}"
    );
    let start = resp.find("\r\n\r\n").map(|i| i + 4).unwrap_or(resp.len());
    assert!(
        resp[start..].contains("invalid_credentials"),
        "the locked answer must match a wrong password, not reveal the lock\n{resp}"
    );
}

/// The lock lives in the database and ends when its delay passes, without a
/// restart or a manual unlock.
#[test]
fn t14_account_lock_lifts_after_the_delay_expires() {
    let env = setup_test_env("t14");
    set_account_delay(&env, 60, 60);
    seed_user(&env.site_dir, "alice", "right");
    let mut guard = spawn_server(&env);

    let wrong = r#"{"username":"alice","password":"bad"}"#;
    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        wrong,
    );
    assert_eq!(parse_status(&resp), 401, "a failure must be 401\n{resp}");

    // Move the lock's end into the past instead of waiting a minute.
    {
        let db = m6_auth::Db::open(&env.site_dir.join("data/auth.db")).expect("open db");
        db.account_lock_set_locked_until("alice", m6_auth::jwt::now_secs() - 1)
            .expect("set the lock end into the past");
    }

    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        r#"{"username":"alice","password":"right"}"#,
    );
    assert_eq!(
        parse_status(&resp),
        200,
        "after the delay expires a correct password must log in\n{resp}"
    );
}

// ─── Shutdown ─────────────────────────────────────────────────────────────────

/// SIGTERM must run the shutdown path, not kill the process, and the socket
/// must be gone afterwards.
///
/// One shutdown sequence lives in `m6_core::signal`, so this test is the same
/// in every service that has one: m6-file, m6-html, m6-http and here. Before
/// that unification this service had neither behaviour. It was killed by the
/// signal, and it left its socket file behind for m6-http to keep in its
/// backend pool.
#[test]
fn sigterm_shuts_down_and_removes_the_socket() {
    let env = setup_test_env("shutdown");

    // The whole lifecycle contract in one call: exit 0 rather than a signal
    // status, the socket removed so m6-http does not keep a dead member in its
    // backend pool, and the three lines logged under the right service name.
    //
    // This used to be written out by hand here, as it was in five other
    // suites, which is how the sixth service ended up with no lifecycle test
    // at all. It is core's now.
    assert_app_lifecycle(
        "m6-auth-server",
        Command::new(binary("m6-auth-server"))
            .arg(&env.site_dir)
            .arg(&env.config_path)
            .env("M6_SOCKET_OVERRIDE", &env.socket_path),
        &env.socket_path,
    );
}

/// With no `[tokens] issuer`, the issuer comes from `[site] domain` in the
/// `site.toml` that the `site_toml` key names, which need not sit in `site_dir`.
#[test]
fn issuer_falls_back_to_the_configured_site_toml() {
    let env = setup_test_env("issuer-site-toml");

    let site_toml = env._key_dir.path().join("site.toml");
    std::fs::write(&site_toml, "[site]\ndomain = \"site.example.com\"\n").unwrap();

    let config = std::fs::read_to_string(&env.config_path).unwrap();
    assert!(config.contains("issuer      = \"test.example.com\"\n"));
    let config = config.replace("issuer      = \"test.example.com\"\n", "");
    let config = format!("site_toml = \"{}\"\n{config}", site_toml.display());
    std::fs::write(&env.config_path, config).unwrap();

    seed_user(&env.site_dir, "ivy", "ivypw");
    let mut guard = spawn_server(&env);

    let body = r#"{"username":"ivy","password":"ivypw"}"#;
    let login_resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        body,
    );
    assert_eq!(parse_status(&login_resp), 200, "{login_resp}");
    let body_start = login_resp.find("\r\n\r\n").map(|i| i + 4).unwrap();
    let json: serde_json::Value = serde_json::from_str(&login_resp[body_start..]).unwrap();
    let access_token = json["access_token"].as_str().unwrap();

    let req = "GET /auth/public-key HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let pk_resp = http_request(&mut guard, &env.socket_path, req);
    let pk_start = pk_resp.find("\r\n\r\n").map(|i| i + 4).unwrap();
    let decoding_key =
        jsonwebtoken::DecodingKey::from_rsa_pem(pk_resp.split_at(pk_start).1.as_bytes())
            .expect("parse public key from PEM");
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
    validation.set_issuer(&["site.example.com"]);
    // The audience falls back to the same name the issuer took.
    validation.set_audience(&["site.example.com"]);
    let result =
        jsonwebtoken::decode::<serde_json::Value>(access_token, &decoding_key, &validation);
    assert!(
        result.is_ok(),
        "issuer was not site.example.com: {:?}",
        result.err()
    );
}

/// The body of `GET /auth/public-key`.
fn public_key_body(svc: &mut Service, env: &TestEnv) -> String {
    let req = "GET /auth/public-key HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let resp = http_request(svc, &env.socket_path, req);
    let at = resp.find("\r\n\r\n").map(|i| i + 4).unwrap_or(0);
    resp[at..].to_string()
}

/// A rotation is: write both key files, then restart the service. The key
/// files are read once at start.
#[test]
fn a_rotated_signing_key_signs_after_a_restart() {
    let env = setup_test_env("rotate");
    let mut guard = spawn_server(&env);
    let key_a = public_key_body(&mut guard, &env);
    assert!(key_a.contains("PUBLIC KEY"), "{key_a}");

    let (private_b, public_b) = generate_test_rsa_keys();
    assert_ne!(public_b, key_a);
    std::fs::write(env._key_dir.path().join("auth.pem"), &private_b).unwrap();
    std::fs::write(env._key_dir.path().join("auth.pub"), &public_b).unwrap();

    // Restart on the same config: the new pair is read at start.
    let status = guard.terminate(m6_core::testkit::STARTUP_BOUND);
    assert!(
        status.success(),
        "m6-auth-server did not stop cleanly, got {status}"
    );
    let mut guard = spawn_server(&env);

    assert_eq!(
        public_key_body(&mut guard, &env),
        public_b,
        "the new key was not served after a restart\n--- output ---\n{}",
        guard.output()
    );
}

/// A private key beside a public key from a different pair is refused at start
/// with exit 2, so a rotation caught between its two writes never serves.
#[test]
fn a_mismatched_key_pair_at_start_exits_2() {
    let env = setup_test_env("rotate-mismatch");
    // A fresh private key, while the public key setup_test_env wrote stays
    // from the first pair, so the two do not match.
    let (private_b, _public_b) = generate_test_rsa_keys();
    std::fs::write(env._key_dir.path().join("auth.pem"), &private_b).unwrap();

    let output = start_failure(&env, "a mismatched key pair");
    assert!(
        output.contains("not a pair"),
        "the error must say the keys are not a pair\n--- output ---\n{output}"
    );
}

// ─── Database ────────────────────────────────────────────────────────────────

/// Four processes open the one empty database at start. The schema batch runs
/// in every open, so this asserts that every instance starts, that the result
/// is one whole schema, and that every instance's connection can use it.
#[test]
fn instances_opening_an_empty_database_at_once_produce_one_schema() {
    let env = setup_test_env("db-concurrent-open");
    let db_path = env.site_dir.join("data/auth.db");

    const INSTANCES: usize = 4;
    let sockets: Vec<PathBuf> = (0..INSTANCES)
        .map(|i| env.site_dir.join(format!("instance-{i}.sock")))
        .collect();

    let mut instances = spawn_instances("m6-auth-server", INSTANCES, |i| {
        let mut cmd = Command::new(binary("m6-auth-server"));
        cmd.arg(&env.site_dir)
            .arg(&env.config_path)
            .env("M6_SOCKET_OVERRIDE", &sockets[i]);
        cmd
    });
    for (svc, socket) in instances.iter_mut().zip(&sockets) {
        wait_until_serving(svc, socket);
    }

    // One whole schema: a user created through another connection is visible
    // to every instance's login below.
    seed_user(&env.site_dir, "alice", "correct_pass");

    let login_body = r#"{"username":"alice","password":"correct_pass"}"#;
    for (svc, socket) in instances.iter_mut().zip(&sockets) {
        let resp = http_request_with_body(
            svc,
            socket,
            "POST",
            "/auth/login",
            "application/json",
            login_body,
        );
        assert_eq!(
            parse_status(&resp),
            200,
            "an instance could not read the schema at {}\n{resp}",
            socket.display()
        );
    }

    // One schema, whole: exactly the seven tables the batch creates, in WAL.
    let conn =
        rusqlite::Connection::open(&db_path).expect("open the database for the schema check");
    let tables: rusqlite::Result<Vec<String>> = {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .expect("prepare the schema query");
        let rows = stmt
            .query_map([], |row| row.get(0))
            .expect("query the schema");
        rows.collect()
    };
    assert_eq!(
        tables.expect("read the table names").join(","),
        "account_locks,api_tokens,enrolment_codes,groups,memberships,passkeys,refresh_tokens,users",
        "the schema batch did not land once and whole"
    );
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("read the journal mode");
    assert_eq!(journal_mode, "wal", "a connection is not in WAL mode");
}

/// A database that cannot be opened stops the service at start: exit 2, an
/// error naming the path, and no socket file.
#[test]
fn a_database_that_cannot_be_opened_stops_the_service_at_start() {
    let env = setup_test_env("db-open-fails");
    let db_path = env.site_dir.join("data/auth.db");
    std::fs::create_dir(&db_path).expect("put a directory where the database was");

    let output = start_failure(&env, "a database that cannot be opened");
    assert!(
        output.contains(&db_path.display().to_string()),
        "the error must name the database path\n--- output ---\n{output}"
    );
    assert!(
        !env.socket_path.exists(),
        "the socket was created before the database open failed"
    );
}

/// The database's directory cannot be created because a regular file sits at
/// its path, so the service exits 2 and the error names the directory.
///
/// The database that cannot be opened test fails inside `Db::open`. This one
/// fails earlier, in the `create_dir_all` that makes `[storage] path`'s parent,
/// which is the branch whose message names the directory.
#[test]
fn a_storage_directory_that_cannot_be_created_names_the_path() {
    let env = setup_test_env("db-dir-is-a-file");
    let data_dir = env.site_dir.join("data");
    std::fs::remove_dir(&data_dir).expect("remove the data directory");
    std::fs::write(&data_dir, b"not a directory").expect("put a file where the data directory was");

    let output = start_failure(&env, "a storage directory that cannot be created");
    assert!(
        output.contains(&data_dir.display().to_string()),
        "the error must name the database directory\n--- output ---\n{output}"
    );
}

// ─── A locked database ───────────────────────────────────────────────────────

/// A login whose refresh-token write meets another process's write lock is
/// deferred, and the loop answers another connection while it waits. With the
/// five-second busy timeout in the loop the login holds the whole process and
/// the public-key request misses its one-second deadline.
#[test]
fn a_locked_database_defers_and_the_service_keeps_serving() {
    let env = setup_test_env("db-busy-defers");
    seed_user(&env.site_dir, "alice", "correct_pass");
    let mut guard = spawn_server(&env);
    let lock = hold_write_lock(&env.site_dir.join("data/auth.db"));

    // One connection throughout, and a request before the locked one: the
    // service has answered on this connection, so the login's bytes reach a
    // loop that is already waiting for them.
    let mut login = UnixStream::connect(&env.socket_path).expect("connect the login");
    login
        .write_all(b"GET /auth/public-key HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .expect("send the public-key request");
    let warm = m6_core::testkit::read_response_event(
        login.try_clone().expect("clone the login socket"),
        "GET",
        RESPONSE_BOUND,
    )
    .expect("the public key");
    assert_eq!(
        parse_status(&String::from_utf8_lossy(&warm)),
        200,
        "the warm-up request must be answered"
    );

    let body = r#"{"username":"alice","password":"correct_pass"}"#;
    login
        .write_all(login_json_request(body).as_bytes())
        .expect("send the login");

    // The login's refresh-token store meets the lock. While it is deferred,
    // another connection must be answered: a read deadline of one second
    // fails the old five-second busy wait in the loop.
    let public_key = http_request_within(
        &mut guard,
        &env.socket_path,
        "GET /auth/public-key HTTP/1.1\r\nHost: localhost\r\n\r\n",
        Duration::from_secs(1),
    );
    assert_eq!(
        parse_status(&public_key),
        200,
        "the public key must answer while the login is deferred\n{public_key}"
    );

    lock.execute_batch("COMMIT").expect("release the lock");

    // The retry happens when the deferred request's five-millisecond deadline
    // passes, and the answer must arrive within two seconds of the release.
    login
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set the login's deadline");
    let answer = m6_core::testkit::read_one(&mut login, "POST").expect("the login's answer");
    let answer = String::from_utf8_lossy(&answer);
    assert_eq!(
        parse_status(&answer),
        200,
        "the deferred login must answer once the lock is released\n{answer}"
    );
    let body_start = answer
        .find("\r\n\r\n")
        .map(|i| i + 4)
        .unwrap_or(answer.len());
    let json: serde_json::Value =
        serde_json::from_str(&answer[body_start..]).expect("the login's JSON body");
    assert!(
        json["access_token"].is_string(),
        "the answer has no access token\n{answer}"
    );
    assert!(
        json["refresh_token"].is_string(),
        "the answer has no refresh token\n{answer}"
    );
}

/// A login that meets the lock for over a second is answered with 503 and a
/// one-second `Retry-After`. The test releases the lock only after it has the
/// 503, so the service must give up on its own rather than wait forever.
#[test]
fn a_database_locked_past_a_second_answers_503() {
    let env = setup_test_env("db-busy-503");
    seed_user(&env.site_dir, "alice", "correct_pass");
    let mut guard = spawn_server(&env);
    let lock = hold_write_lock(&env.site_dir.join("data/auth.db"));

    let body = r#"{"username":"alice","password":"correct_pass"}"#;
    let answer = http_request_within(
        &mut guard,
        &env.socket_path,
        &login_json_request(body),
        Duration::from_secs(3),
    );
    assert_eq!(
        parse_status(&answer),
        503,
        "a lock held past a second must answer 503\n{answer}"
    );
    assert_eq!(
        get_header(&answer, "Retry-After"),
        Some("1"),
        "the 503 must carry a one-second Retry-After\n{answer}"
    );

    lock.execute_batch("COMMIT").expect("release the lock");
}

// ─── The 2026-12-03 security review fixes ─────────────────────────────────────

/// A refresh rotates the token: the first use answers a NEW refresh token and
/// marks the presented one used. Presenting the old token again within the
/// grace window is a race (two tabs that expired at once), not theft, so it is
/// answered with fresh tokens and the successor stays live.
#[test]
fn a_refresh_rotates_the_token_and_reuse_within_the_grace_is_answered() {
    let env = setup_test_env("rotate-grace");
    seed_user(&env.site_dir, "lena", "lenapw");
    let mut guard = spawn_server(&env);

    let login = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        r#"{"username":"lena","password":"lenapw"}"#,
    );
    assert_eq!(parse_status(&login), 200, "login failed\n{login}");
    let refresh = response_json(&login)["refresh_token"]
        .as_str()
        .expect("a refresh token")
        .to_string();

    // The first refresh succeeds and returns a new refresh token.
    let first = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/refresh",
        "application/json",
        &format!(r#"{{"refresh_token":"{refresh}"}}"#),
    );
    assert_eq!(
        parse_status(&first),
        200,
        "the first refresh must succeed\n{first}"
    );
    let rotated = response_json(&first)["refresh_token"]
        .as_str()
        .expect("the rotated refresh token")
        .to_string();
    assert_ne!(rotated, refresh, "a refresh must rotate the token");

    // The racing tab presents the same old token at once: within the grace
    // window it is answered with fresh tokens, not signed out.
    let reuse = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/refresh",
        "application/json",
        &format!(r#"{{"refresh_token":"{refresh}"}}"#),
    );
    assert_eq!(
        parse_status(&reuse),
        200,
        "reuse within the grace window is answered\n{reuse}"
    );
    assert!(
        response_json(&reuse)["refresh_token"].is_string(),
        "the racing tab receives a refresh token\n{reuse}"
    );

    // The successor from the first refresh is still live: the grace answer
    // did not revoke the user's tokens.
    let after = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/refresh",
        "application/json",
        &format!(r#"{{"refresh_token":"{rotated}"}}"#),
    );
    assert_eq!(
        parse_status(&after),
        200,
        "the successor must stay live after an in-grace reuse\n{after}"
    );
}

/// A refresh token presented again after the grace window has passed is the
/// reuse signal: 401, and every refresh token of the user is revoked.
#[test]
fn a_refresh_reuse_after_the_grace_revokes_every_token() {
    let env = setup_test_env("rotate-reuse");
    seed_user(&env.site_dir, "mara", "marapw");
    let mut guard = spawn_server(&env);

    let login = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        r#"{"username":"mara","password":"marapw"}"#,
    );
    assert_eq!(parse_status(&login), 200, "login failed\n{login}");
    let refresh = response_json(&login)["refresh_token"]
        .as_str()
        .expect("a refresh token")
        .to_string();

    let first = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/refresh",
        "application/json",
        &format!(r#"{{"refresh_token":"{refresh}"}}"#),
    );
    assert_eq!(parse_status(&first), 200, "the first refresh\n{first}");
    let rotated = response_json(&first)["refresh_token"]
        .as_str()
        .expect("the rotated refresh token")
        .to_string();

    // Age the old token's rotation past the grace window without sleeping.
    let db_path = env.site_dir.join("data/auth.db");
    let conn = rusqlite::Connection::open(&db_path).expect("open the database");
    let old_hash = m6_auth::jwt::hash_token(&refresh);
    conn.execute(
        "UPDATE refresh_tokens SET rotated_at = ?1 WHERE token_hash = ?2",
        rusqlite::params![m6_auth::jwt::now_secs() - 11, old_hash],
    )
    .expect("age the rotation");
    drop(conn);

    let reuse = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/refresh",
        "application/json",
        &format!(r#"{{"refresh_token":"{refresh}"}}"#),
    );
    assert_eq!(
        parse_status(&reuse),
        401,
        "reuse after the grace window is refused\n{reuse}"
    );

    let after = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/refresh",
        "application/json",
        &format!(r#"{{"refresh_token":"{rotated}"}}"#),
    );
    assert_eq!(
        parse_status(&after),
        401,
        "reuse after the grace revokes every token, the successor included\n{after}"
    );
}

/// A browser logout ends every refresh token of the user, not only the one the
/// cookie named: a copied refresh token from another session must die with the
/// session that logged out.
#[test]
fn a_browser_logout_revokes_every_refresh_token_of_the_user() {
    let env = setup_test_env("logout-revoke-all");
    seed_user(&env.site_dir, "nel", "nelpw");
    let mut guard = spawn_server(&env);

    let first = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        r#"{"username":"nel","password":"nelpw"}"#,
    );
    let second = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        r#"{"username":"nel","password":"nelpw"}"#,
    );
    assert_eq!(parse_status(&first), 200, "first login\n{first}");
    assert_eq!(parse_status(&second), 200, "second login\n{second}");
    let first_refresh = response_json(&first)["refresh_token"]
        .as_str()
        .expect("the first refresh token")
        .to_string();
    let second_refresh = response_json(&second)["refresh_token"]
        .as_str()
        .expect("the second refresh token")
        .to_string();

    // Log out from the first session.
    let logout = http_request(
        &mut guard,
        &env.socket_path,
        &format!(
            "POST /auth/logout HTTP/1.1\r\nHost: localhost\r\nCookie: refresh={first_refresh}\r\nContent-Length: 0\r\n\r\n"
        ),
    );
    assert_eq!(parse_status(&logout), 302, "logout failed\n{logout}");

    // The second session's refresh token is revoked too.
    let refresh = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/refresh",
        "application/json",
        &format!(r#"{{"refresh_token":"{second_refresh}"}}"#),
    );
    assert_eq!(
        parse_status(&refresh),
        401,
        "the other session's refresh token must be revoked\n{refresh}"
    );
}

/// A cross-site form post to the login route is refused 403, whether the browser
/// says `Sec-Fetch-Site: cross-site` or sends an `Origin` naming another host.
/// A client that sends neither header is allowed, keeping old clients working.
#[test]
fn a_cross_site_login_post_is_refused() {
    let env = setup_test_env("csrf-login");
    seed_user(&env.site_dir, "mara", "marapw");
    let mut guard = spawn_server(&env);

    let body = r#"{"username":"mara","password":"marapw"}"#;
    let cross_origin = http_request(
        &mut guard,
        &env.socket_path,
        &format!(
            "POST /auth/login HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nOrigin: https://evil.example\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        ),
    );
    assert_eq!(
        parse_status(&cross_origin),
        403,
        "an Origin naming another host must be refused\n{cross_origin}"
    );

    let cross_fetch = http_request(
        &mut guard,
        &env.socket_path,
        &format!(
            "POST /auth/login HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nSec-Fetch-Site: cross-site\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        ),
    );
    assert_eq!(
        parse_status(&cross_fetch),
        403,
        "Sec-Fetch-Site cross-site must be refused\n{cross_fetch}"
    );

    let plain = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        body,
    );
    assert_eq!(
        parse_status(&plain),
        200,
        "a client with neither header must still log in\n{plain}"
    );
}

/// A cookie carried in a later `Cookie` header field is read the same as one in
/// the first: HTTP/2 and HTTP/3 clients may split the fields.
#[test]
fn a_refresh_cookie_in_a_later_field_is_read() {
    let env = setup_test_env("cookie-fields");
    seed_user(&env.site_dir, "nora", "norapw");
    let mut guard = spawn_server(&env);

    let login = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        r#"{"username":"nora","password":"norapw"}"#,
    );
    assert_eq!(parse_status(&login), 200, "login failed\n{login}");
    let refresh = response_json(&login)["refresh_token"]
        .as_str()
        .expect("a refresh token")
        .to_string();

    // The refresh cookie is in the SECOND Cookie field.
    let resp = http_request(
        &mut guard,
        &env.socket_path,
        &format!(
            "POST /auth/refresh HTTP/1.1\r\nHost: localhost\r\nCookie: other=1\r\nCookie: refresh={refresh}\r\nContent-Length: 0\r\n\r\n"
        ),
    );
    assert_eq!(
        parse_status(&resp),
        302,
        "the refresh cookie in a later field must be read\n{resp}"
    );
    assert!(
        get_all_headers(&resp, "Set-Cookie")
            .iter()
            .any(|c| c.starts_with("session=")),
        "a refresh must issue a session cookie\n{resp}"
    );
}

/// An API logout checks the token's row the way `/check` does: a revoked API
/// token is refused 401 and does not revoke the user's refresh tokens.
#[test]
fn a_revoked_api_token_is_refused_at_logout() {
    let env = setup_test_env("api-logout");
    seed_user(&env.site_dir, "olga", "olgapw");
    let mut guard = spawn_server(&env);

    let login = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        r#"{"username":"olga","password":"olgapw"}"#,
    );
    assert_eq!(parse_status(&login), 200, "login failed\n{login}");
    let refresh = response_json(&login)["refresh_token"]
        .as_str()
        .expect("a refresh token")
        .to_string();

    let user_id = {
        let db = m6_auth::Db::open(&env.site_dir.join("data/auth.db")).expect("open db");
        db.user_get("olga").expect("get").expect("olga exists").id
    };
    let token = mint_api_token(&env, &user_id, "olga");
    let hash = m6_auth::jwt::hash_token(&token);
    let api = {
        let db = m6_auth::Db::open(&env.site_dir.join("data/auth.db")).expect("open db");
        db.api_token_create(
            &user_id,
            "olga",
            "test",
            &hash,
            m6_auth::jwt::now_secs() + 900,
        )
        .expect("create the api token")
    };
    {
        let db = m6_auth::Db::open(&env.site_dir.join("data/auth.db")).expect("open db");
        db.api_token_revoke(&api.id).expect("revoke the api token");
    }

    let logout = http_request(
        &mut guard,
        &env.socket_path,
        &format!(
            "POST /auth/logout HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"
        ),
    );
    assert_eq!(
        parse_status(&logout),
        401,
        "a revoked API token must be refused at logout\n{logout}"
    );

    // The refusal must not have revoked the user's live refresh token.
    let after = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/refresh",
        "application/json",
        &format!(r#"{{"refresh_token":"{refresh}"}}"#),
    );
    assert_eq!(
        parse_status(&after),
        200,
        "a refused API logout must not revoke the live refresh token\n{after}"
    );
}
