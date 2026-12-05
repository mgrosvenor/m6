//! The forced password change, asserted at the wire.
//!
//! When a user's `must_change_password` flag is set, a correct login issues a
//! normal session and refresh token, and sends the browser to the configured
//! change page. `POST /check` refuses that session with the distinguishable
//! `password_change_required` on every route except the one whose requirement
//! is `password-change`, so the browser cannot reach a protected page until
//! the password changes through `POST /auth/password`, which accepts the
//! normal session and then issues fresh session and refresh tokens.

#![allow(
    clippy::disallowed_methods,
    reason = "test code: threads, sleeps and blocking clients drive the service from outside"
)]

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use m6_core::testkit::{binary, read_response, wait, Service, RESPONSE_BOUND};

const ISSUER: &str = "test.example.com";

struct TestEnv {
    _temp: tempfile::TempDir,
    site_dir: PathBuf,
    config_path: PathBuf,
    socket_path: PathBuf,
    check_socket_path: PathBuf,
    db_path: PathBuf,
    _key_dir: tempfile::TempDir,
}

/// Build a test environment whose config carries the given extra sections
/// after the required ones. An empty string gives the defaults.
fn setup_test_env(id: &str, extra: &str) -> TestEnv {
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

{extra}"#,
        db = db_path.display(),
        issuer = ISSUER,
        private_key = private_key_path.display(),
        public_key = public_key_path.display(),
        extra = extra,
    );
    std::fs::write(&config_path, &config).unwrap();

    std::fs::create_dir_all(site_dir.join("data")).unwrap();
    std::fs::write(site_dir.join("site.toml"), "").unwrap();

    let socket_path = temp.path().join(format!("{id}.sock"));
    let check_socket_path = temp.path().join(format!("{id}-check.sock"));

    TestEnv {
        _temp: temp,
        site_dir,
        config_path,
        socket_path,
        check_socket_path,
        db_path,
        _key_dir: key_dir,
    }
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

/// Spawn the server on both sockets and wait until the primary accepts.
fn spawn_server(env: &TestEnv) -> Service {
    let mut svc = Service::spawn(
        "m6-auth-server",
        Command::new(binary("m6-auth-server"))
            .arg(&env.site_dir)
            .arg(&env.config_path)
            .env("M6_SOCKET_OVERRIDE", &env.socket_path)
            .env("M6_CHECK_SOCKET_OVERRIDE", &env.check_socket_path),
    );
    svc.wait_for_path(&env.socket_path, m6_core::testkit::STARTUP_BOUND);
    svc.wait_for_path(&env.check_socket_path, m6_core::testkit::STARTUP_BOUND);
    svc.wait_for_started(m6_core::testkit::STARTUP_BOUND);
    assert!(
        wait::for_unix(&env.socket_path, Duration::from_secs(10)),
        "m6-auth-server created {} but never accepted a connection\n--- output ---\n{}",
        env.socket_path.display(),
        svc.output()
    );
    svc
}

/// Create a test user with the must-change flag set, at bcrypt's lowest cost.
fn seed_must_change_user(env: &TestEnv, username: &str, password: &str) {
    std::fs::create_dir_all(env.db_path.parent().unwrap()).unwrap();
    let db = m6_auth::Db::open(&env.db_path).expect("open db");
    db.user_create_with_cost_and_must_change(username, password, &["user"], 4, true)
        .expect("create user");
}

fn seed_user(env: &TestEnv, username: &str, password: &str) {
    std::fs::create_dir_all(env.db_path.parent().unwrap()).unwrap();
    let db = m6_auth::Db::open(&env.db_path).expect("open db");
    db.user_create_with_cost(username, password, &["user"], 4)
        .expect("create user");
}

/// POST a form body to `path`, with the given `Cookie` header (empty for none).
fn form_request(
    svc: &mut Service,
    socket_path: &Path,
    path: &str,
    cookie: &str,
    body: &str,
) -> String {
    let cookie_line = if cookie.is_empty() {
        String::new()
    } else {
        format!("Cookie: {cookie}\r\n")
    };
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/x-www-form-urlencoded\r\n{cookie_line}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    http_request(svc, socket_path, &req)
}

fn json_login_request(body: &str) -> String {
    format!(
        "POST /auth/login HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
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

/// POST to `/check` on the check socket with the given bearer token.
fn check(env: &TestEnv, token: &str) -> String {
    check_with_require(env, token, "")
}

/// POST to `/check` carrying the route's `require` in `X-Require`, the way the
/// edge names a route. An empty `require` sends no header, as an ordinary
/// protected route does.
fn check_with_require(env: &TestEnv, token: &str, require: &str) -> String {
    let mut stream = UnixStream::connect(&env.check_socket_path)
        .unwrap_or_else(|e| panic!("connect {:?}: {}", env.check_socket_path, e));
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let require_line = if require.is_empty() {
        String::new()
    } else {
        format!("X-Require: {require}\r\n")
    };
    let req = format!(
        "POST /check HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n{require_line}Content-Length: 0\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).unwrap();
    let resp = m6_core::testkit::read_one(&mut stream, "POST").unwrap_or_else(|e| panic!("{e}"));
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

/// The value of the first `Set-Cookie` line for `name`, or empty.
fn cookie_value<'a>(resp: &'a str, name: &str) -> &'a str {
    for line in resp.lines() {
        let (key, rest) = match line.trim_start().split_once(':') {
            Some((k, r)) => (k, r),
            None => continue,
        };
        if !key.eq_ignore_ascii_case("set-cookie") {
            continue;
        }
        let rest = rest.trim();
        if let Some(eq) = rest.find('=') {
            if rest[..eq].trim() == name {
                // The value is up to the first ';'.
                let value = &rest[eq + 1..];
                return value.split(';').next().unwrap_or("").trim();
            }
        }
    }
    ""
}

/// The form login for a user whose flag is set: 302 to the change page and a
/// normal session in the `session` cookie.
fn login_for_session(svc: &mut Service, env: &TestEnv, username: &str, password: &str) -> String {
    let body = format!("username={username}&password={password}&next=/members");
    let resp = form_request(svc, &env.socket_path, "/auth/login", "", &body);
    assert_eq!(
        parse_status(&resp),
        302,
        "the flag-set login should redirect\n{resp}"
    );
    let session = cookie_value(&resp, "session");
    assert!(
        !session.is_empty(),
        "the flag-set login should set a normal session cookie\n{resp}"
    );
    session.to_string()
}

// ─── Tests ────────────────────────────────────────────────────────────────────

/// A correct password with the flag set answers 302 to the change page and
/// issues a normal session and refresh token, so the browser can reach the
/// change page and the change route itself.
#[test]
fn a_flag_set_login_redirects_to_the_change_page_and_issues_a_session() {
    let env = setup_test_env("mc-redirect", "");
    seed_must_change_user(&env, "alice", "correct_pass");
    let mut guard = spawn_server(&env);

    let body = "username=alice&password=correct_pass&next=/members";
    let resp = form_request(&mut guard, &env.socket_path, "/auth/login", "", body);

    assert_eq!(parse_status(&resp), 302, "expected 302\n{resp}");
    let location = get_header(&resp, "Location").unwrap_or("");
    assert!(
        location.starts_with("/change-password?next="),
        "expected the change page with next, got: {location}"
    );

    let session = cookie_value(&resp, "session");
    assert!(!session.is_empty(), "no session cookie\n{resp}");
    let cookies = get_all_headers(&resp, "Set-Cookie");
    let has_refresh = cookies
        .iter()
        .any(|c| c.to_ascii_lowercase().starts_with("refresh="));
    assert!(
        has_refresh,
        "a flag-set login must still issue a refresh token\n{cookies:?}"
    );
}

/// The session a flag-set login issues is refused at `/check` on an ordinary
/// route with the distinguishable `password_change_required`, and accepted
/// when the route's requirement is `password-change`.
#[test]
fn a_flag_set_session_is_refused_except_on_the_change_page() {
    let env = setup_test_env("mc-check", "");
    seed_must_change_user(&env, "alice", "correct_pass");
    let mut guard = spawn_server(&env);

    let session = login_for_session(&mut guard, &env, "alice", "correct_pass");

    let refused = check(&env, &session);
    assert_eq!(
        parse_status(&refused),
        403,
        "the flag-set session must be refused on an ordinary route\n{refused}"
    );
    let start = refused
        .find("\r\n\r\n")
        .map(|i| i + 4)
        .unwrap_or(refused.len());
    let body: serde_json::Value = serde_json::from_str(&refused[start..]).expect("valid JSON");
    assert_eq!(body["error"], "password_change_required", "{refused}");

    let allowed = check_with_require(&env, &session, "password-change");
    assert_eq!(
        parse_status(&allowed),
        200,
        "the flag-set session must reach the change page\n{allowed}"
    );
}

/// A JSON login with the flag set answers 200 with the normal access and
/// refresh tokens, and no change-password token exists anymore.
#[test]
fn a_flag_set_json_login_returns_normal_tokens() {
    let env = setup_test_env("mc-json", "");
    seed_must_change_user(&env, "bob", "pass123");
    let mut guard = spawn_server(&env);

    let resp = http_request(
        &mut guard,
        &env.socket_path,
        &json_login_request(r#"{"username":"bob","password":"pass123"}"#),
    );
    assert_eq!(parse_status(&resp), 200, "expected 200\n{resp}");
    let start = resp.find("\r\n\r\n").map(|i| i + 4).unwrap_or(resp.len());
    let body: serde_json::Value = serde_json::from_str(&resp[start..]).expect("valid JSON");
    assert!(
        body["access_token"].is_string() && body["refresh_token"].is_string(),
        "a flag-set JSON login must return the normal tokens: {body}"
    );
    assert!(
        body.get("change_password_token").is_none(),
        "the change-password token is gone: {body}"
    );
}

/// A good current password and a valid new password issues a normal session
/// and clears the flag, so the next login works normally.
#[test]
fn a_good_password_change_issues_a_normal_session_and_clears_the_flag() {
    let env = setup_test_env("mc-change", "");
    seed_must_change_user(&env, "carol", "correct_pass");
    let mut guard = spawn_server(&env);

    let session = login_for_session(&mut guard, &env, "carol", "correct_pass");
    let body =
        "current_password=correct_pass&new_password=new_pass_123&new_password_confirm=new_pass_123&next=/members";
    let resp = form_request(
        &mut guard,
        &env.socket_path,
        "/auth/password",
        &format!("session={session}"),
        body,
    );

    assert_eq!(parse_status(&resp), 302, "expected 302\n{resp}");
    assert_eq!(
        get_header(&resp, "Location").unwrap_or(""),
        "/members",
        "the change should send the browser to next\n{resp}"
    );
    let session = cookie_value(&resp, "session");
    assert!(!session.is_empty(), "no new session cookie\n{resp}");
    let has_refresh = get_all_headers(&resp, "Set-Cookie")
        .iter()
        .any(|c| c.to_ascii_lowercase().starts_with("refresh="));
    assert!(has_refresh, "no refresh cookie after the change\n{resp}");

    // The new session is a real session: /check answers 200.
    let check_resp = check(&env, session);
    assert_eq!(
        parse_status(&check_resp),
        200,
        "new session refused at /check\n{check_resp}"
    );

    // The flag is cleared: a fresh login issues a normal session (and JSON login
    // returns access and refresh tokens, not a change token).
    let login = http_request(
        &mut guard,
        &env.socket_path,
        &json_login_request(r#"{"username":"carol","password":"new_pass_123"}"#),
    );
    assert_eq!(parse_status(&login), 200, "relogin failed\n{login}");
    let start = login.find("\r\n\r\n").map(|i| i + 4).unwrap_or(login.len());
    let body: serde_json::Value = serde_json::from_str(&login[start..]).expect("valid JSON");
    assert!(
        body["access_token"].is_string() && body.get("change_password_token").is_none(),
        "the flag was not cleared: {body}"
    );
}

/// A normal session can change the password: the route takes a session access
/// token.
#[test]
fn a_normal_session_can_change_the_password() {
    let env = setup_test_env("mc-session", "");
    seed_user(&env, "dave", "correct_pass");
    let mut guard = spawn_server(&env);

    let body = "username=dave&password=correct_pass&next=/";
    let login = form_request(&mut guard, &env.socket_path, "/auth/login", "", body);
    assert_eq!(parse_status(&login), 302, "login failed\n{login}");
    let session = cookie_value(&login, "session");
    assert!(!session.is_empty(), "no session cookie\n{login}");

    let change = "current_password=correct_pass&new_password=changed_pass_9&new_password_confirm=changed_pass_9&next=/members";
    let resp = form_request(
        &mut guard,
        &env.socket_path,
        "/auth/password",
        &format!("session={session}"),
        change,
    );
    assert_eq!(parse_status(&resp), 302, "expected 302\n{resp}");
    assert_eq!(
        get_header(&resp, "Location").unwrap_or(""),
        "/members",
        "the change should send the browser to next\n{resp}"
    );
}

/// A wrong current password is refused and counts toward the account lock.
#[test]
fn a_wrong_current_password_is_refused_and_counts_toward_the_lock() {
    // The per-IP throttle is off (`window_secs = 0`) so it does not mask the
    // account lock this test drives.
    let env = setup_test_env("mc-lock", "[rate_limit]\nwindow_secs = 0\n");
    seed_must_change_user(&env, "erin", "correct_pass");
    let mut guard = spawn_server(&env);

    let session = login_for_session(&mut guard, &env, "erin", "correct_pass");

    let body =
        "current_password=wrong_pass&new_password=new_pass_123&new_password_confirm=new_pass_123&next=/members";
    let resp = form_request(
        &mut guard,
        &env.socket_path,
        "/auth/password",
        &format!("session={session}"),
        body,
    );
    assert_eq!(parse_status(&resp), 302, "expected 302\n{resp}");
    let location = get_header(&resp, "Location").unwrap_or("");
    assert!(
        location.contains("error=invalid_current"),
        "expected invalid_current, got: {location}"
    );

    let db = m6_auth::Db::open(&env.db_path).unwrap();
    let lock = db.account_lock_status("erin").unwrap();
    assert_eq!(
        lock.failures, 1,
        "one wrong current password must record one failure"
    );
}

/// A blocked address answers 429 on the password route before the password is
/// checked, the same as login. A per-IP budget of one is exhausted by the first
/// wrong current password, so a second account from the same address is 429
/// before its account lock is ever consulted.
#[test]
fn a_blocked_address_gets_429_on_the_password_route() {
    let env = setup_test_env(
        "mc-throttle",
        "[rate_limit]\nmax_attempts = 1\nwindow_secs = 900\n",
    );
    seed_must_change_user(&env, "ivan", "correct_pass");
    seed_must_change_user(&env, "irene", "correct_pass");
    let mut guard = spawn_server(&env);

    let session_a = login_for_session(&mut guard, &env, "ivan", "correct_pass");
    let session_b = login_for_session(&mut guard, &env, "irene", "correct_pass");
    let body =
        "current_password=wrong_pass&new_password=new_pass_123&new_password_confirm=new_pass_123&next=/members";

    let resp = form_request(
        &mut guard,
        &env.socket_path,
        "/auth/password",
        &format!("session={session_a}"),
        body,
    );
    assert_eq!(
        parse_status(&resp),
        302,
        "the first wrong password is 302\n{resp}"
    );

    let resp = form_request(
        &mut guard,
        &env.socket_path,
        "/auth/password",
        &format!("session={session_b}"),
        body,
    );
    assert_eq!(
        parse_status(&resp),
        429,
        "a second account from the same address is throttled\n{resp}"
    );
}

/// A mismatched, too-short or same-as-current new password is refused with a
/// stable error code.
#[test]
fn a_mismatched_too_short_or_same_as_current_new_password_is_refused() {
    let env = setup_test_env("mc-validate", "");
    seed_must_change_user(&env, "frank", "correct_pass");
    let mut guard = spawn_server(&env);

    let session = login_for_session(&mut guard, &env, "frank", "correct_pass");

    let cases = [
        ("mismatch", "current_password=correct_pass&new_password=aaaaaaaaaaaa&new_password_confirm=bbbbbbbbbbbb&next=/members"),
        ("too_short", "current_password=correct_pass&new_password=short&new_password_confirm=short&next=/members"),
        ("same_as_current", "current_password=correct_pass&new_password=correct_pass&new_password_confirm=correct_pass&next=/members"),
    ];
    for (code, body) in cases {
        let resp = form_request(
            &mut guard,
            &env.socket_path,
            "/auth/password",
            &format!("session={session}"),
            body,
        );
        assert_eq!(parse_status(&resp), 302, "expected 302 for {code}\n{resp}");
        let location = get_header(&resp, "Location").unwrap_or("");
        assert!(
            location.contains(&format!("error={code}")),
            "expected error={code}, got: {location}"
        );
    }
}

/// A change-password request with no credential is sent to the login page.
#[test]
fn a_change_with_no_credential_goes_to_the_login_page() {
    let env = setup_test_env("mc-no-cred", "");
    seed_must_change_user(&env, "grace", "correct_pass");
    let mut guard = spawn_server(&env);

    let body =
        "current_password=correct_pass&new_password=new_pass_123&new_password_confirm=new_pass_123&next=/members";
    let resp = form_request(&mut guard, &env.socket_path, "/auth/password", "", body);
    assert_eq!(parse_status(&resp), 302, "expected 302\n{resp}");
    let location = get_header(&resp, "Location").unwrap_or("");
    assert_eq!(
        location, "/login",
        "a credentialless change should go to the login page, got: {location}"
    );
}

/// The `[routes] change_password_page` and `[password] min_password_length`
/// keys are honoured.
#[test]
fn configured_change_page_and_min_length_are_used() {
    let env = setup_test_env(
        "mc-config",
        "[routes]\nchange_password_page = \"/reset\"\n\n[password]\nmin_password_length = 4\n",
    );
    seed_must_change_user(&env, "heidi", "correct_pass");
    let mut guard = spawn_server(&env);

    let body = "username=heidi&password=correct_pass&next=/members";
    let resp = form_request(&mut guard, &env.socket_path, "/auth/login", "", body);
    assert_eq!(parse_status(&resp), 302, "expected 302\n{resp}");
    let location = get_header(&resp, "Location").unwrap_or("");
    assert!(
        location.starts_with("/reset?next="),
        "expected the configured change page, got: {location}"
    );

    let session = cookie_value(&resp, "session");
    assert!(!session.is_empty(), "no session cookie\n{resp}");
    let body =
        "current_password=correct_pass&new_password=wxyz&new_password_confirm=wxyz&next=/members";
    let resp = form_request(
        &mut guard,
        &env.socket_path,
        "/auth/password",
        &format!("session={session}"),
        body,
    );
    assert_eq!(parse_status(&resp), 302, "expected 302\n{resp}");
    assert_eq!(
        get_header(&resp, "Location").unwrap_or(""),
        "/members",
        "a four-character password should pass the configured minimum\n{resp}"
    );
}

/// An invalid `[routes] change_password_page` stops the start and names the
/// setting.
#[test]
fn an_invalid_change_password_page_stops_the_start() {
    let env = setup_test_env(
        "mc-bad-page",
        "[routes]\nchange_password_page = \"reset\"\n",
    );
    let mut svc = Service::spawn(
        "m6-auth-server",
        Command::new(binary("m6-auth-server"))
            .arg(&env.site_dir)
            .arg(&env.config_path)
            .env("M6_SOCKET_OVERRIDE", &env.socket_path)
            .env("M6_CHECK_SOCKET_OVERRIDE", &env.check_socket_path),
    );
    let status = svc
        .wait_for_exit(std::time::Instant::now() + m6_core::testkit::STARTUP_BOUND)
        .unwrap_or_else(|| {
            panic!(
                "m6-auth-server did not stop for a bad change page\n--- output ---\n{}",
                svc.output()
            )
        });
    assert_eq!(status.code(), Some(2), "should exit 2\n{}", svc.output());
    assert!(
        svc.output().contains("[routes] change_password_page"),
        "the error should name [routes] change_password_page\n--- output ---\n{}",
        svc.output()
    );
}

// ─── The audit log fields ────────────────────────────────────────────────────

/// Every JSON log line whose `fields.message` is `message`.
fn log_lines(output: &str, message: &str) -> Vec<serde_json::Value> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|v| v["fields"]["message"] == message)
        .collect()
}

/// Wait until the service has written at least `expected` lines of `message`.
///
/// The log is buffered, so a line is not in [`Service::output`] the moment the
/// response is out. Polling here closes that race, and returns the lines the
/// caller asserts on, or the lines so far after the bound, so the assertion
/// still reports what was missing.
fn wait_for_log_lines(guard: &Service, message: &str, expected: usize) -> Vec<serde_json::Value> {
    let deadline = std::time::Instant::now() + m6_core::testkit::STARTUP_BOUND;
    loop {
        let lines = log_lines(&guard.output(), message);
        if lines.len() >= expected || std::time::Instant::now() >= deadline {
            return lines;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// A login failure names the username (cleaned) only when the account exists,
/// and says `known_user` either way; the answer is the same.
#[test]
fn a_login_failure_log_names_the_username_and_whether_it_exists() {
    let env = setup_test_env("log-login-fail", "");
    seed_user(&env, "alice", "correct_pass");
    let mut guard = spawn_server(&env);

    let wrong = form_request(
        &mut guard,
        &env.socket_path,
        "/auth/login",
        "",
        "username=alice&password=wrong_pass",
    );
    assert_eq!(parse_status(&wrong), 302, "{wrong}");
    let ghost = form_request(
        &mut guard,
        &env.socket_path,
        "/auth/login",
        "",
        "username=ghost&password=wrong_pass",
    );
    assert_eq!(parse_status(&ghost), 302, "{ghost}");

    let lines = wait_for_log_lines(&guard, "login failure", 2);
    assert_eq!(lines.len(), 2, "one line per failure\n{}", guard.output());
    let real = lines
        .iter()
        .find(|l| l["fields"]["username"] == "alice")
        .expect("the real user's failure line");
    assert_eq!(real["fields"]["known_user"], true);
    assert_eq!(real["fields"]["reason"], "invalid_credentials");
    let missing = lines
        .iter()
        .find(|l| l["fields"]["known_user"] == false)
        .expect("the missing user's failure line");
    assert!(
        missing["fields"].get("username").is_none(),
        "a missing user's username must not be logged: {}",
        missing
    );
}

/// A hostile username that names a real account is escaped into one log field,
/// so control characters cannot forge fields or break the one-line shape.
#[test]
fn a_hostile_username_is_escaped_into_one_log_field() {
    let hostile = "evil\r\n\t\0\u{1b}[31m\" ip=1.2.3.4";
    let env = setup_test_env("log-hostile", "");
    seed_user(&env, hostile, "right_pass");
    let mut guard = spawn_server(&env);

    let encoded = m6_core::request::url_encode(hostile);
    let body = format!("username={encoded}&password=x");
    let resp = form_request(&mut guard, &env.socket_path, "/auth/login", "", &body);
    assert_eq!(parse_status(&resp), 302, "{resp}");

    let lines = wait_for_log_lines(&guard, "login failure", 1);
    assert_eq!(lines.len(), 1, "one line\n{}", guard.output());
    let username = lines[0]["fields"]["username"]
        .as_str()
        .expect("a username field");
    assert!(
        !username.contains('\n')
            && !username.contains('\r')
            && !username.contains('\t')
            && !username.contains('\0'),
        "no raw control characters survive: {username:?}"
    );
    assert!(
        username.contains("\\0"),
        "NUL is escaped readably, not dropped: {username:?}"
    );
    assert!(
        !username.contains('\u{1b}'),
        "no raw ANSI escape survives: {username:?}"
    );
    assert!(
        username.contains("\\r\\n"),
        "CRLF is escaped readably, not dropped: {username:?}"
    );
    assert!(
        username.contains("\\u{1b}"),
        "the ANSI escape is escaped readably: {username:?}"
    );
    // The value is one field: the forged `ip=1.2.3.4` is part of the username,
    // not a second `ip` field on the line.
    assert_eq!(
        lines[0]["fields"]["ip"].as_str(),
        Some("unix"),
        "the forged ip stayed inside the username: {}",
        lines[0]
    );
}

/// One wrong password logs "account locked" with the delay, and a later
/// attempt during the delay logs "login refused, account locked". The delay is
/// set to a minute so the second attempt cannot race the lock's expiry.
#[test]
fn the_lock_and_the_refusal_are_logged() {
    let env = setup_test_env(
        "log-lock",
        "[rate_limit]\nwindow_secs = 0\naccount_delay_initial_secs = 60\n",
    );
    seed_user(&env, "bob", "correct_pass");
    let mut guard = spawn_server(&env);

    let resp = form_request(
        &mut guard,
        &env.socket_path,
        "/auth/login",
        "",
        "username=bob&password=wrong_pass",
    );
    assert_eq!(parse_status(&resp), 302, "{resp}");
    let locked = wait_for_log_lines(&guard, "account locked", 1);
    assert_eq!(locked.len(), 1, "one lock line\n{}", guard.output());
    assert_eq!(locked[0]["fields"]["username"], "bob");
    assert_eq!(locked[0]["fields"]["delay_secs"], 60);

    // A correct password is still refused, and the attempt is logged.
    let resp = form_request(
        &mut guard,
        &env.socket_path,
        "/auth/login",
        "",
        "username=bob&password=correct_pass",
    );
    assert_eq!(
        parse_status(&resp),
        302,
        "locked account is still 302\n{resp}"
    );
    let refused = wait_for_log_lines(&guard, "login refused, account locked", 1);
    assert_eq!(refused.len(), 1, "one refusal line\n{}", guard.output());
    assert_eq!(refused[0]["fields"]["username"], "bob");
}

/// A password-change failure names the username, and the account always exists
/// there because it came from the token's subject.
#[test]
fn a_password_change_failure_log_names_the_username() {
    let env = setup_test_env("log-pw-fail", "");
    seed_must_change_user(&env, "carol", "correct_pass");
    let mut guard = spawn_server(&env);

    let session = login_for_session(&mut guard, &env, "carol", "correct_pass");
    let resp = form_request(
        &mut guard,
        &env.socket_path,
        "/auth/password",
        &format!("session={session}"),
        "current_password=wrong&new_password=new_pass_123&new_password_confirm=new_pass_123&next=/",
    );
    assert_eq!(parse_status(&resp), 302, "{resp}");

    let lines = wait_for_log_lines(&guard, "password change failure", 1);
    assert_eq!(lines.len(), 1, "one line\n{}", guard.output());
    assert_eq!(lines[0]["fields"]["username"], "carol");
    assert_eq!(lines[0]["fields"]["known_user"], true);
    assert_eq!(lines[0]["fields"]["reason"], "invalid_current");
}

/// A browser logout names the user the refresh token belonged to, and leaves
/// the field empty when no token was presented.
#[test]
fn a_browser_logout_logs_the_user_id() {
    let env = setup_test_env("log-logout", "");
    seed_user(&env, "dave", "correct_pass");
    let expected_id = {
        let db = m6_auth::Db::open(&env.db_path).unwrap();
        db.user_get("dave").unwrap().expect("dave exists").id
    };
    let mut guard = spawn_server(&env);

    let login = form_request(
        &mut guard,
        &env.socket_path,
        "/auth/login",
        "",
        "username=dave&password=correct_pass&next=/",
    );
    assert_eq!(parse_status(&login), 302, "{login}");
    let refresh = cookie_value(&login, "refresh");
    assert!(!refresh.is_empty(), "no refresh cookie\n{login}");

    let with_token = form_request(
        &mut guard,
        &env.socket_path,
        "/auth/logout",
        &format!("refresh={refresh}"),
        "",
    );
    assert_eq!(parse_status(&with_token), 302, "{with_token}");
    let without_token = form_request(&mut guard, &env.socket_path, "/auth/logout", "", "");
    assert_eq!(parse_status(&without_token), 302, "{without_token}");

    // The info line is buffered; stop flushes it.
    let status = guard.terminate(std::time::Duration::from_secs(10));
    assert!(status.success(), "clean shutdown: {status}");
    let lines = log_lines(&guard.output(), "logout (browser)");
    assert_eq!(lines.len(), 2, "two logouts\n{}", guard.output());
    let named = lines
        .iter()
        .find(|l| l["fields"]["user_id"].as_str() == Some(expected_id.as_str()))
        .expect("the logout that named its user");
    assert_eq!(named["fields"]["user_id"], expected_id);
    let anonymous = lines
        .iter()
        .find(|l| l["fields"]["user_id"].as_str() == Some(""))
        .expect("the logout with no token");
    assert_eq!(anonymous["fields"]["user_id"], "");
}
