#![allow(
    clippy::disallowed_methods,
    reason = "test code: blocking clients drive the service from outside"
)]

//! Passkey registration and authentication, driven end to end through the real
//! `m6-auth-server` binary with a virtual authenticator.
//!
//! The virtual authenticator is `webauthn-authenticator-rs`'s `SoftToken`, the
//! same project's in-memory passkey. It performs the real ES256 ceremony, so a
//! test here is a real registration and a real assertion, not a stub.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;

use m6_auth::webauthn::{
    CreationChallengeResponse, RegisterPublicKeyCredential, RequestChallengeResponse,
};
use m6_core::testkit::{binary, read_response, Service, RESPONSE_BOUND};
use webauthn_authenticator_rs::prelude::Url;
use webauthn_authenticator_rs::softtoken::SoftToken;
use webauthn_authenticator_rs::AuthenticatorBackend;

const RP_ID: &str = "example.com";
const RP_ORIGIN: &str = "https://example.com";
/// A second origin under the same relying-party id, used by the test that a
/// list lets one passkey work on every host the fleet serves.
const RP_ORIGIN_SECOND: &str = "https://sub.example.com";

/// The origin the virtual authenticator signs for on the happy path.
fn origin() -> Url {
    Url::parse(RP_ORIGIN).expect("a valid origin")
}

/// A subdomain the relying-party id admits: a valid suffix of it, so the virtual
/// authenticator signs it, and the server then accepts or refuses it by whether
/// the list names it.
fn wrong_origin() -> Url {
    Url::parse(RP_ORIGIN_SECOND).expect("a valid origin")
}

// ─── Test fixtures ────────────────────────────────────────────────────────────

struct TestEnv {
    _temp: tempfile::TempDir,
    site_dir: PathBuf,
    config_path: PathBuf,
    socket_path: PathBuf,
    _key_dir: tempfile::TempDir,
}

/// The `[passkey]` block a test uses, chosen by the caller.
fn default_passkey_block() -> String {
    format!(
        "[passkey]\nrp_id = \"{}\"\nrp_origins = [\"{}\"]\n",
        RP_ID, RP_ORIGIN
    )
}

/// A `[passkey]` block with two origins: the happy-path origin and a second host
/// the site serves, so a passkey registered on one works on the other.
fn two_origin_passkey_block() -> String {
    format!(
        "[passkey]\nrp_id = \"{}\"\nrp_origins = [\"{}\", \"{}\"]\n",
        RP_ID, RP_ORIGIN, RP_ORIGIN_SECOND
    )
}

fn setup_test_env(id: &str, passkey: &str) -> TestEnv {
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

    // Generate an RSA key pair the way a deployment does.
    let private_key_path = key_dir.path().join("auth.pem");
    let public_key_path = key_dir.path().join("auth.pub");
    let generated = Command::new("openssl")
        .args(["genrsa", "-out"])
        .arg(&private_key_path)
        .arg("2048")
        .output()
        .expect("openssl genrsa");
    assert!(
        generated.status.success(),
        "openssl genrsa failed: {}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let exported = Command::new("openssl")
        .args(["rsa", "-in"])
        .arg(&private_key_path)
        .args(["-pubout", "-out"])
        .arg(&public_key_path)
        .output()
        .expect("openssl rsa -pubout");
    assert!(
        exported.status.success(),
        "openssl rsa -pubout failed: {}",
        String::from_utf8_lossy(&exported.stderr)
    );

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
{}
"#,
        db_path,
        private_key_path.display(),
        public_key_path.display(),
        passkey,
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

/// Create a user and an enrolment code for them, before the server starts.
/// Returns the user id, which is the WebAuthn user handle.
fn seed_user_with_code(
    env: &TestEnv,
    username: &str,
    password: &str,
    code: &str,
    expires_in: i64,
) -> String {
    let db_path = env.site_dir.join("data/auth.db");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let db = m6_auth::Db::open(&db_path).expect("open db");
    let user = db
        .user_create_with_cost(username, password, &["user"], 4)
        .expect("create user");
    let code_hash = m6_auth::jwt::hash_token(code);
    let expires_at = m6_auth::jwt::now_secs() + expires_in;
    db.enrolment_code_issue(&user.id, &code_hash, expires_at)
        .expect("issue the enrolment code");
    user.id
}

fn spawn_server(env: &TestEnv) -> Service {
    let mut svc = Service::spawn(
        "m6-auth-server",
        Command::new(binary("m6-auth-server"))
            .arg(&env.site_dir)
            .arg(&env.config_path)
            .env("M6_SOCKET_OVERRIDE", &env.socket_path),
    );
    svc.wait_for_path(&env.socket_path, m6_core::testkit::STARTUP_BOUND);
    svc.wait_for_started(m6_core::testkit::STARTUP_BOUND);
    assert!(
        m6_core::testkit::wait::for_unix(&env.socket_path, m6_core::testkit::STARTUP_BOUND),
        "m6-auth-server created {} but never accepted a connection\n--- output ---\n{}",
        env.socket_path.display(),
        svc.output()
    );
    svc
}

/// Spawn `m6-auth-server` expecting a start failure, and return its output.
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

// ─── HTTP helpers ─────────────────────────────────────────────────────────────

fn http_request(svc: &mut Service, socket_path: &Path, request: &str) -> String {
    let mut stream = UnixStream::connect(socket_path).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let method = request.split(' ').next().unwrap_or("");
    let resp = read_response(svc, stream, method, RESPONSE_BOUND).unwrap_or_else(|e| panic!("{e}"));
    String::from_utf8_lossy(&resp).into_owned()
}

fn http_request_with_body(
    svc: &mut Service,
    socket_path: &Path,
    method: &str,
    path: &str,
    content_type: &str,
    body: &str,
) -> String {
    let req = format!(
        "{} {} HTTP/1.1\r\nHost: localhost\r\nContent-Type: {}\r\nContent-Length: {}\r\n\r\n{}",
        method,
        path,
        content_type,
        body.len(),
        body
    );
    http_request(svc, socket_path, &req)
}

fn parse_status(resp: &str) -> u16 {
    resp.split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn json_body(resp: &str) -> serde_json::Value {
    let at = resp.find("\r\n\r\n").map(|i| i + 4).unwrap_or(resp.len());
    serde_json::from_str(&resp[at..])
        .unwrap_or_else(|e| panic!("a JSON body was expected: {e}\n--- response ---\n{resp}"))
}

/// Every value of one response header, so a response with two `Set-Cookie`
/// headers yields both.
fn header_values<'a>(resp: &'a str, name: &str) -> Vec<&'a str> {
    let headers = resp.split("\r\n\r\n").next().unwrap_or("");
    headers
        .split("\r\n")
        .filter_map(|line| {
            line.split_once(':')
                .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.trim())
        })
        .collect()
}

fn header_value<'a>(resp: &'a str, name: &str) -> Option<&'a str> {
    header_values(resp, name).into_iter().next()
}

/// Start a registration with an enrolment code, returning the challenge id and
/// the creation options.
fn begin_enrol(
    svc: &mut Service,
    socket_path: &Path,
    code: &str,
    name: &str,
) -> (String, CreationChallengeResponse) {
    let body = serde_json::json!({ "enrolment_code": code, "name": name }).to_string();
    let resp = http_request_with_body(
        svc,
        socket_path,
        "POST",
        "/auth/passkey/enrol/begin",
        "application/json",
        &body,
    );
    assert_eq!(parse_status(&resp), 200, "begin enrolment failed\n{resp}");
    let parsed = json_body(&resp);
    let challenge_id = parsed["challenge_id"]
        .as_str()
        .expect("challenge_id")
        .to_string();
    let options: CreationChallengeResponse =
        serde_json::from_value(parsed["options"].clone()).expect("the creation options");
    (challenge_id, options)
}

/// Complete an enrolment registration.
fn finish_enrol(
    svc: &mut Service,
    socket_path: &Path,
    challenge_id: &str,
    reg: &RegisterPublicKeyCredential,
) -> String {
    let body = serde_json::json!({
        "challenge_id": challenge_id,
        "credential": serde_json::to_value(reg).expect("serialise the registration"),
    })
    .to_string();
    http_request_with_body(
        svc,
        socket_path,
        "POST",
        "/auth/passkey/enrol/finish",
        "application/json",
        &body,
    )
}

/// Start an authentication for a username.
fn begin_auth(
    svc: &mut Service,
    socket_path: &Path,
    username: &str,
) -> (String, RequestChallengeResponse) {
    let body = serde_json::json!({ "username": username }).to_string();
    let resp = http_request_with_body(
        svc,
        socket_path,
        "POST",
        "/auth/passkey/authenticate/begin",
        "application/json",
        &body,
    );
    assert_eq!(parse_status(&resp), 200, "begin auth failed\n{resp}");
    let parsed = json_body(&resp);
    let challenge_id = parsed["challenge_id"]
        .as_str()
        .expect("challenge_id")
        .to_string();
    let options: RequestChallengeResponse =
        serde_json::from_value(parsed["options"].clone()).expect("the request options");
    (challenge_id, options)
}

/// Complete an authentication.
fn finish_auth(
    svc: &mut Service,
    socket_path: &Path,
    challenge_id: &str,
    cred: &m6_auth::webauthn::PublicKeyCredential,
) -> String {
    let body = serde_json::json!({
        "challenge_id": challenge_id,
        "credential": serde_json::to_value(cred).expect("serialise the assertion"),
    })
    .to_string();
    http_request_with_body(
        svc,
        socket_path,
        "POST",
        "/auth/passkey/authenticate/finish",
        "application/json",
        &body,
    )
}

/// Complete an authentication as a browser: the request carries the
/// `Sec-Fetch-Site` header only a browser sends, so the answer sets the session
/// and refresh cookies and returns `next` only, never the token pair in the
/// body.
fn finish_auth_browser(
    svc: &mut Service,
    socket_path: &Path,
    challenge_id: &str,
    cred: &m6_auth::webauthn::PublicKeyCredential,
) -> String {
    let body = serde_json::json!({
        "challenge_id": challenge_id,
        "credential": serde_json::to_value(cred).expect("serialise the assertion"),
    })
    .to_string();
    let req = format!(
        "POST /auth/passkey/authenticate/finish HTTP/1.1\r\nHost: localhost\r\nSec-Fetch-Site: same-origin\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    http_request(svc, socket_path, &req)
}

/// Sign in with a password and return the access token.
fn password_login(svc: &mut Service, socket_path: &Path, username: &str, password: &str) -> String {
    let body = serde_json::json!({ "username": username, "password": password }).to_string();
    let resp = http_request_with_body(
        svc,
        socket_path,
        "POST",
        "/auth/login",
        "application/json",
        &body,
    );
    assert_eq!(parse_status(&resp), 200, "password login failed\n{resp}");
    json_body(&resp)["access_token"]
        .as_str()
        .expect("the access token")
        .to_string()
}

/// Start a registration with a session bearer token and a second factor.
fn begin_register_with_session(
    svc: &mut Service,
    socket_path: &Path,
    token: &str,
    body: serde_json::Value,
) -> String {
    let body = body.to_string();
    let req = format!(
        "POST /auth/passkey/register/begin HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        token,
        body.len(),
        body
    );
    http_request(svc, socket_path, &req)
}

/// Register a passkey with an enrolment code and return its credential id.
fn register_with_code(
    svc: &mut Service,
    socket_path: &Path,
    soft: &mut SoftToken,
    code: &str,
    name: &str,
) -> String {
    let (challenge_id, ccr) = begin_enrol(svc, socket_path, code, name);
    let reg = soft
        .perform_register(origin(), ccr.public_key, 60000)
        .expect("register");
    let resp = finish_enrol(svc, socket_path, &challenge_id, &reg);
    assert_eq!(parse_status(&resp), 200, "register failed\n{resp}");
    json_body(&resp)["id"].as_str().unwrap().to_string()
}

// ─── Tests ────────────────────────────────────────────────────────────────────

/// The whole ceremony: register with an enrolment code, then sign in with the
/// passkey, and the sign-in answers with the same tokens a password login does.
#[test]
fn register_with_an_enrolment_code_then_sign_in() {
    let env = setup_test_env("passkey-round-trip", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    let (token, _cert) = SoftToken::new(true).expect("a virtual authenticator");
    let mut soft = token;

    // Register.
    let (challenge_id, ccr) = begin_enrol(&mut guard, &env.socket_path, "code-1234", "phone");
    let reg = soft
        .perform_register(origin(), ccr.public_key, 60000)
        .expect("the virtual authenticator registers");
    let resp = finish_enrol(&mut guard, &env.socket_path, &challenge_id, &reg);
    assert_eq!(parse_status(&resp), 200, "finish register failed\n{resp}");
    let body = json_body(&resp);
    assert!(
        body["id"].is_string(),
        "the answer names the credential id\n{body}"
    );
    assert_eq!(
        body["name"], "phone",
        "the answer names the passkey label\n{body}"
    );

    // Sign in.
    let (challenge_id, rcr) = begin_auth(&mut guard, &env.socket_path, "alice");
    let cred = soft
        .perform_auth(origin(), rcr.public_key, 60000)
        .expect("the virtual authenticator asserts");
    let resp = finish_auth(&mut guard, &env.socket_path, &challenge_id, &cred);
    assert_eq!(parse_status(&resp), 200, "finish auth failed\n{resp}");
    let body = json_body(&resp);
    assert!(body["access_token"].is_string(), "no access token\n{body}");
    assert!(
        body["refresh_token"].is_string(),
        "no refresh token\n{body}"
    );
    assert!(body["next"].is_string(), "no next target\n{body}");
}

/// A successful passkey sign-in sets the same session and refresh cookies a
/// password login sets, so m6-http, /check, refresh and logout are unchanged.
#[test]
fn a_successful_sign_in_sets_the_session_and_refresh_cookies() {
    let env = setup_test_env("passkey-cookies", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    let (token, _cert) = SoftToken::new(true).expect("a virtual authenticator");
    let mut soft = token;

    let (challenge_id, ccr) = begin_enrol(&mut guard, &env.socket_path, "code-1234", "phone");
    let reg = soft
        .perform_register(origin(), ccr.public_key, 60000)
        .expect("register");
    assert_eq!(
        parse_status(&finish_enrol(
            &mut guard,
            &env.socket_path,
            &challenge_id,
            &reg
        )),
        200
    );

    let (challenge_id, rcr) = begin_auth(&mut guard, &env.socket_path, "alice");
    let cred = soft
        .perform_auth(origin(), rcr.public_key, 60000)
        .expect("assert");
    let resp = finish_auth_browser(&mut guard, &env.socket_path, &challenge_id, &cred);
    assert_eq!(parse_status(&resp), 200, "finish auth failed\n{resp}");

    // The browser answer carries no token in the body: page script must never
    // read one.
    let body = json_body(&resp);
    assert!(
        body["next"].is_string()
            && body.get("access_token").is_none()
            && body.get("refresh_token").is_none(),
        "the browser answer is next only, never a token\n{resp}"
    );

    let cookies = header_values(&resp, "set-cookie");
    let session = cookies
        .iter()
        .find(|c| c.starts_with("session="))
        .unwrap_or_else(|| panic!("the session cookie is missing\n{resp}"));
    assert!(
        session.contains("HttpOnly")
            && session.contains("Secure")
            && session.contains("SameSite=Lax")
            && session.contains("Path=/"),
        "the session cookie is not hardened: {session}"
    );
    assert!(
        cookies.iter().any(|c| c.starts_with("refresh=")),
        "the refresh cookie is missing\n{resp}"
    );
}

/// A challenge id is single-use: finishing it twice is refused.
#[test]
fn a_replayed_challenge_is_refused() {
    let env = setup_test_env("passkey-replay", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    let (token, _cert) = SoftToken::new(true).expect("a virtual authenticator");
    let mut soft = token;

    let (challenge_id, ccr) = begin_enrol(&mut guard, &env.socket_path, "code-1234", "phone");
    let reg = soft
        .perform_register(origin(), ccr.public_key, 60000)
        .expect("register");
    assert_eq!(
        parse_status(&finish_enrol(
            &mut guard,
            &env.socket_path,
            &challenge_id,
            &reg
        )),
        200,
        "the first finish succeeds"
    );
    let replay = finish_enrol(&mut guard, &env.socket_path, &challenge_id, &reg);
    assert_eq!(
        parse_status(&replay),
        400,
        "a replayed challenge id is refused\n{replay}"
    );
}

/// Every origin the list names works: a passkey registered on one host of the
/// fleet authenticates on the other, because the relying-party id is the shared
/// parent domain and both origins are allowed.
#[test]
fn every_origin_in_the_list_authenticates() {
    let env = setup_test_env("passkey-every-origin", &two_origin_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    let (token, _cert) = SoftToken::new(true).expect("a virtual authenticator");
    let mut soft = token;

    // Register on the first origin.
    let (challenge_id, ccr) = begin_enrol(&mut guard, &env.socket_path, "code-1234", "phone");
    let reg = soft
        .perform_register(origin(), ccr.public_key, 60000)
        .expect("register on the first origin");
    assert_eq!(
        parse_status(&finish_enrol(
            &mut guard,
            &env.socket_path,
            &challenge_id,
            &reg
        )),
        200
    );

    // Authenticate on the second origin the list names.
    let (challenge_id, rcr) = begin_auth(&mut guard, &env.socket_path, "alice");
    let cred = soft
        .perform_auth(wrong_origin(), rcr.public_key, 60000)
        .expect("the virtual authenticator signs the second origin");
    let resp = finish_auth(&mut guard, &env.socket_path, &challenge_id, &cred);
    assert_eq!(
        parse_status(&resp),
        200,
        "an origin the list names is accepted\n{resp}"
    );
}

/// The single `rp_origin` key a config wrote before the list existed is still
/// accepted and means the one-entry list.
#[test]
fn the_single_origin_key_still_works() {
    let env = setup_test_env(
        "passkey-single-origin",
        "[passkey]\nrp_id = \"example.com\"\nrp_origin = \"https://example.com\"\n",
    );
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    let (token, _cert) = SoftToken::new(true).expect("a virtual authenticator");
    let mut soft = token;

    let (challenge_id, ccr) = begin_enrol(&mut guard, &env.socket_path, "code-1234", "phone");
    let reg = soft
        .perform_register(origin(), ccr.public_key, 60000)
        .expect("register");
    assert_eq!(
        parse_status(&finish_enrol(
            &mut guard,
            &env.socket_path,
            &challenge_id,
            &reg
        )),
        200
    );

    let (challenge_id, rcr) = begin_auth(&mut guard, &env.socket_path, "alice");
    let cred = soft
        .perform_auth(origin(), rcr.public_key, 60000)
        .expect("assert");
    let resp = finish_auth(&mut guard, &env.socket_path, &challenge_id, &cred);
    assert_eq!(
        parse_status(&resp),
        200,
        "the single origin key works as a one-entry list\n{resp}"
    );
}

/// A config that names both the list and the single key is ambiguous and stops
/// the start, exit 2, rather than guessing which one to trust.
#[test]
fn a_config_naming_both_origin_forms_stops_the_start() {
    let env = setup_test_env(
        "passkey-both-origin-forms",
        "[passkey]\nrp_id = \"example.com\"\nrp_origins = [\"https://example.com\"]\nrp_origin = \"https://example.com\"\n",
    );
    let output = start_failure(&env, "both origin forms");
    assert!(
        output.contains("rp_origins") && output.contains("rp_origin"),
        "the failure names both keys: {output}"
    );
}

/// An assertion whose client data names a different origin is refused.
#[test]
fn an_authentication_with_a_wrong_origin_is_refused() {
    let env = setup_test_env("passkey-wrong-origin", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    let (token, _cert) = SoftToken::new(true).expect("a virtual authenticator");
    let mut soft = token;

    let (challenge_id, ccr) = begin_enrol(&mut guard, &env.socket_path, "code-1234", "phone");
    let reg = soft
        .perform_register(origin(), ccr.public_key, 60000)
        .expect("register");
    assert_eq!(
        parse_status(&finish_enrol(
            &mut guard,
            &env.socket_path,
            &challenge_id,
            &reg
        )),
        200
    );

    let (challenge_id, rcr) = begin_auth(&mut guard, &env.socket_path, "alice");
    let cred = soft
        .perform_auth(wrong_origin(), rcr.public_key, 60000)
        .expect("the virtual authenticator signs the wrong origin");
    let resp = finish_auth(&mut guard, &env.socket_path, &challenge_id, &cred);
    assert_eq!(
        parse_status(&resp),
        401,
        "a wrong origin is refused\n{resp}"
    );
}

/// A config whose relying-party id is not an effective domain of the origin
/// stops the start, exit 2.
#[test]
fn a_wrong_relying_party_id_stops_the_start() {
    let env = setup_test_env(
        "passkey-wrong-rp-id",
        "[passkey]\nrp_id = \"evil.example.net\"\nrp_origins = [\"https://example.com\"]\n",
    );
    let output = start_failure(&env, "a wrong relying-party id");
    assert!(
        output.contains("rp_id"),
        "the failure names the rp_id: {output}"
    );
}

/// A cloned authenticator is refused: after a sign-in advances the server's
/// stored counter, a second authenticator with the older counter is rejected.
#[test]
fn a_cloned_authenticator_is_refused() {
    let env = setup_test_env("passkey-clone", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    let (token, _cert) = SoftToken::new(true).expect("a virtual authenticator");
    let mut soft = token;

    let (challenge_id, ccr) = begin_enrol(&mut guard, &env.socket_path, "code-1234", "phone");
    let reg = soft
        .perform_register(origin(), ccr.public_key, 60000)
        .expect("register");
    assert_eq!(
        parse_status(&finish_enrol(
            &mut guard,
            &env.socket_path,
            &challenge_id,
            &reg
        )),
        200
    );

    // The clone is the authenticator's state right after registration, before
    // any assertion advanced its counter. The SoftToken persists as CBOR, the
    // format its own file-backed form uses.
    let clone_bytes = soft.to_cbor().expect("serialise the authenticator");

    // The original signs in once, advancing the server's stored counter.
    let (challenge_id, rcr) = begin_auth(&mut guard, &env.socket_path, "alice");
    let cred = soft
        .perform_auth(origin(), rcr.public_key, 60000)
        .expect("assert with the original");
    assert_eq!(
        parse_status(&finish_auth(
            &mut guard,
            &env.socket_path,
            &challenge_id,
            &cred
        )),
        200,
        "the original signs in"
    );

    // The clone, still at its pre-assertion counter, is refused.
    let mut clone = SoftToken::from_cbor(&clone_bytes).expect("deserialise the clone");
    let (challenge_id, rcr) = begin_auth(&mut guard, &env.socket_path, "alice");
    let cred = clone
        .perform_auth(origin(), rcr.public_key, 60000)
        .expect("assert with the clone");
    let resp = finish_auth(&mut guard, &env.socket_path, &challenge_id, &cred);
    assert_eq!(
        parse_status(&resp),
        401,
        "a cloned authenticator is refused\n{resp}"
    );
}

/// An expired enrolment code is refused.
#[test]
fn an_expired_enrolment_code_is_refused() {
    let env = setup_test_env("passkey-expired-code", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "expired-code", -1);
    let mut guard = spawn_server(&env);

    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/passkey/enrol/begin",
        "application/json",
        r#"{"enrolment_code":"expired-code","name":"phone"}"#,
    );
    assert_eq!(
        parse_status(&resp),
        401,
        "an expired enrolment code is refused\n{resp}"
    );
}

/// A reused enrolment code is refused: one redemption only.
#[test]
fn a_reused_enrolment_code_is_refused() {
    let env = setup_test_env("passkey-reused-code", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    let (token, _cert) = SoftToken::new(true).expect("a virtual authenticator");
    let mut soft = token;

    // First redemption succeeds.
    let (challenge_id, ccr) = begin_enrol(&mut guard, &env.socket_path, "code-1234", "phone");
    let reg = soft
        .perform_register(origin(), ccr.public_key, 60000)
        .expect("register");
    assert_eq!(
        parse_status(&finish_enrol(
            &mut guard,
            &env.socket_path,
            &challenge_id,
            &reg
        )),
        200
    );

    // Second redemption with the same code is refused before the ceremony.
    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/passkey/enrol/begin",
        "application/json",
        r#"{"enrolment_code":"code-1234","name":"other"}"#,
    );
    assert_eq!(
        parse_status(&resp),
        401,
        "a reused enrolment code is refused\n{resp}"
    );
}

/// A begin for a missing user answers the same 200 shape as a real user, so
/// the response does not reveal whether the username exists, and every begin
/// counts against the per-address budget: the sixth begin from one address is
/// throttled.
#[test]
fn a_missing_user_begin_is_indistinguishable_and_counts_against_the_rate_limit() {
    let env = setup_test_env("passkey-begin-rate-limit", &default_passkey_block());
    let mut guard = spawn_server(&env);

    for _ in 0..5 {
        let body = serde_json::json!({ "username": "ghost" }).to_string();
        let resp = http_request_with_body(
            &mut guard,
            &env.socket_path,
            "POST",
            "/auth/passkey/authenticate/begin",
            "application/json",
            &body,
        );
        assert_eq!(
            parse_status(&resp),
            200,
            "a missing user answers 200 with a placeholder\n{resp}"
        );
        assert!(
            json_body(&resp)["challenge_id"].is_string(),
            "the placeholder names a challenge id\n{resp}"
        );
    }

    let body = serde_json::json!({ "username": "ghost" }).to_string();
    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/passkey/authenticate/begin",
        "application/json",
        &body,
    );
    assert_eq!(
        parse_status(&resp),
        429,
        "the sixth begin is throttled\n{resp}"
    );
}

/// A begin for a real account that has no passkey answers the same 200
/// placeholder as a missing user, so the response does not say the account
/// has no passkey either.
#[test]
fn an_account_with_no_passkey_is_indistinguishable_from_a_missing_user() {
    let env = setup_test_env("passkey-begin-no-passkey", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    let missing = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/passkey/authenticate/begin",
        "application/json",
        r#"{"username":"ghost"}"#,
    );
    let present_without_passkey = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/passkey/authenticate/begin",
        "application/json",
        r#"{"username":"alice"}"#,
    );
    assert_eq!(parse_status(&missing), 200, "missing user\n{missing}");
    assert_eq!(
        parse_status(&present_without_passkey),
        200,
        "an account with no passkey\n{present_without_passkey}"
    );
    // Both name a challenge id and options, so the shape is the same.
    assert!(
        json_body(&missing)["challenge_id"].is_string()
            && json_body(&present_without_passkey)["challenge_id"].is_string(),
        "both answers carry a challenge id"
    );
    assert!(
        json_body(&missing)["options"]["publicKey"].is_object()
            && json_body(&present_without_passkey)["options"]["publicKey"].is_object(),
        "both answers carry the request options"
    );
}

/// Passwordless mode refuses a password login.
#[test]
fn passwordless_mode_refuses_a_password_login() {
    let env = setup_test_env(
        "passkey-passwordless",
        "[passkey]\nrp_id = \"example.com\"\nrp_origins = [\"https://example.com\"]\npasswordless = true\n",
    );
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        r#"{"username":"alice","password":"alicepw"}"#,
    );
    assert_eq!(
        parse_status(&resp),
        404,
        "a password login is refused in passwordless mode\n{resp}"
    );
}

/// A signed-in user can list and remove their passkeys.
#[test]
fn a_signed_in_user_lists_and_removes_a_passkey() {
    let env = setup_test_env("passkey-list-delete", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    let (token, _cert) = SoftToken::new(true).expect("a virtual authenticator");
    let mut soft = token;

    let (challenge_id, ccr) = begin_enrol(&mut guard, &env.socket_path, "code-1234", "phone");
    let reg = soft
        .perform_register(origin(), ccr.public_key, 60000)
        .expect("register");
    let register_resp = finish_enrol(&mut guard, &env.socket_path, &challenge_id, &reg);
    assert_eq!(parse_status(&register_resp), 200);
    let cred_id = json_body(&register_resp)["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Sign in to obtain the session cookie.
    let (challenge_id, rcr) = begin_auth(&mut guard, &env.socket_path, "alice");
    let cred = soft
        .perform_auth(origin(), rcr.public_key, 60000)
        .expect("assert");
    let sign_in = finish_auth_browser(&mut guard, &env.socket_path, &challenge_id, &cred);
    assert_eq!(parse_status(&sign_in), 200);
    let session = header_value(&sign_in, "set-cookie").unwrap().to_string();
    let cookie = session.split(';').next().unwrap().to_string();

    // List.
    let list_req = format!(
        "GET /auth/passkeys HTTP/1.1\r\nHost: localhost\r\nCookie: {}\r\n\r\n",
        cookie
    );
    let list_resp = http_request(&mut guard, &env.socket_path, &list_req);
    assert_eq!(parse_status(&list_resp), 200, "list failed\n{list_resp}");
    let list = json_body(&list_resp);
    let passkeys = list["passkeys"].as_array().expect("a passkeys array");
    assert_eq!(passkeys.len(), 1, "one passkey is listed\n{list}");
    assert_eq!(passkeys[0]["id"], cred_id, "the listed id matches\n{list}");

    // Delete, presenting the current password as the second factor.
    let delete_body =
        serde_json::json!({ "id": cred_id, "current_password": "alicepw" }).to_string();
    let delete_req = format!(
        "POST /auth/passkeys/delete HTTP/1.1\r\nHost: localhost\r\nCookie: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        cookie,
        delete_body.len(),
        delete_body
    );
    let delete_resp = http_request(&mut guard, &env.socket_path, &delete_req);
    assert_eq!(
        parse_status(&delete_resp),
        200,
        "delete failed\n{delete_resp}"
    );

    // The list is empty now.
    let list_req = format!(
        "GET /auth/passkeys HTTP/1.1\r\nHost: localhost\r\nCookie: {}\r\n\r\n",
        cookie
    );
    let list_resp = http_request(&mut guard, &env.socket_path, &list_req);
    assert_eq!(parse_status(&list_resp), 200);
    assert_eq!(
        json_body(&list_resp)["passkeys"].as_array().unwrap().len(),
        0,
        "the deleted passkey is gone\n{list_resp}"
    );
}

/// A session-authorized registration refuses a wrong current password.
#[test]
fn a_signed_in_registration_refuses_a_wrong_password() {
    let env = setup_test_env("passkey-register-wrong-pw", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);
    let token = password_login(&mut guard, &env.socket_path, "alice", "alicepw");

    let resp = begin_register_with_session(
        &mut guard,
        &env.socket_path,
        &token,
        serde_json::json!({ "current_password": "wrong", "name": "phone" }),
    );
    assert_eq!(
        parse_status(&resp),
        401,
        "a wrong current password is refused\n{resp}"
    );
    assert_eq!(
        json_body(&resp)["error"],
        "invalid_second_factor",
        "the refusal names no reason\n{resp}"
    );
}

/// A session-authorized registration refuses a missing current password.
#[test]
fn a_signed_in_registration_refuses_a_missing_password() {
    let env = setup_test_env("passkey-register-missing-pw", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);
    let token = password_login(&mut guard, &env.socket_path, "alice", "alicepw");

    let resp = begin_register_with_session(
        &mut guard,
        &env.socket_path,
        &token,
        serde_json::json!({ "name": "phone" }),
    );
    assert_eq!(
        parse_status(&resp),
        401,
        "a missing current password is refused\n{resp}"
    );
    assert_eq!(
        json_body(&resp)["error"],
        "invalid_second_factor",
        "the refusal names no reason\n{resp}"
    );
}

/// A session-authorized registration accepts the account's current password.
#[test]
fn a_signed_in_registration_accepts_the_current_password() {
    let env = setup_test_env("passkey-register-correct-pw", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);
    let token = password_login(&mut guard, &env.socket_path, "alice", "alicepw");

    let resp = begin_register_with_session(
        &mut guard,
        &env.socket_path,
        &token,
        serde_json::json!({ "current_password": "alicepw", "name": "phone" }),
    );
    assert_eq!(
        parse_status(&resp),
        200,
        "the correct current password starts the registration\n{resp}"
    );
    assert!(
        json_body(&resp)["challenge_id"].is_string(),
        "the answer names the challenge id\n{resp}"
    );
}

/// Deleting a passkey refuses a wrong current password.
#[test]
fn a_passkey_delete_refuses_a_wrong_password() {
    let env = setup_test_env("passkey-delete-wrong-pw", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    let (token, _cert) = SoftToken::new(true).expect("a virtual authenticator");
    let mut soft = token;
    let cred_id = register_with_code(
        &mut guard,
        &env.socket_path,
        &mut soft,
        "code-1234",
        "phone",
    );
    let access = password_login(&mut guard, &env.socket_path, "alice", "alicepw");

    let body = serde_json::json!({ "id": cred_id, "current_password": "wrong" }).to_string();
    let req = format!(
        "POST /auth/passkeys/delete HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        access,
        body.len(),
        body
    );
    let resp = http_request(&mut guard, &env.socket_path, &req);
    assert_eq!(
        parse_status(&resp),
        401,
        "a wrong current password is refused\n{resp}"
    );
    assert_eq!(
        json_body(&resp)["error"],
        "invalid_second_factor",
        "the refusal names no reason\n{resp}"
    );
}

/// An account with no password authorises a registration with an assertion from
/// one of its already-registered passkeys.
#[test]
fn a_passwordless_account_authorises_registration_with_a_passkey_assertion() {
    let env = setup_test_env("passkey-register-assertion", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    let (token, _cert) = SoftToken::new(true).expect("a virtual authenticator");
    let mut soft = token;
    register_with_code(
        &mut guard,
        &env.socket_path,
        &mut soft,
        "code-1234",
        "phone",
    );
    let access = password_login(&mut guard, &env.socket_path, "alice", "alicepw");

    // The account becomes passwordless.
    let db = m6_auth::Db::open(&env.site_dir.join("data/auth.db")).expect("open the database");
    db.user_clear_password("alice").expect("clear the password");

    // A valid assertion from an already-registered passkey is the second factor.
    let (challenge_id, rcr) = begin_auth(&mut guard, &env.socket_path, "alice");
    let cred = soft
        .perform_auth(origin(), rcr.public_key, 60000)
        .expect("assert");
    let resp = begin_register_with_session(
        &mut guard,
        &env.socket_path,
        &access,
        serde_json::json!({
            "name": "laptop",
            "challenge_id": challenge_id,
            "credential": serde_json::to_value(cred).expect("serialise the assertion"),
        }),
    );
    assert_eq!(
        parse_status(&resp),
        200,
        "the assertion authorises the registration\n{resp}"
    );

    // A missing assertion is refused.
    let resp = begin_register_with_session(
        &mut guard,
        &env.socket_path,
        &access,
        serde_json::json!({ "name": "laptop" }),
    );
    assert_eq!(
        parse_status(&resp),
        401,
        "a missing assertion is refused\n{resp}"
    );
    assert_eq!(
        json_body(&resp)["error"],
        "invalid_second_factor",
        "the refusal names no reason\n{resp}"
    );
}

/// An account with no password authorises a deletion with an assertion from one
/// of its already-registered passkeys.
#[test]
fn a_passwordless_account_authorises_deletion_with_a_passkey_assertion() {
    let env = setup_test_env("passkey-delete-assertion", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    let (token, _cert) = SoftToken::new(true).expect("a virtual authenticator");
    let mut soft = token;
    let cred_id = register_with_code(
        &mut guard,
        &env.socket_path,
        &mut soft,
        "code-1234",
        "phone",
    );
    let access = password_login(&mut guard, &env.socket_path, "alice", "alicepw");

    let db = m6_auth::Db::open(&env.site_dir.join("data/auth.db")).expect("open the database");
    db.user_clear_password("alice").expect("clear the password");

    let (challenge_id, rcr) = begin_auth(&mut guard, &env.socket_path, "alice");
    let cred = soft
        .perform_auth(origin(), rcr.public_key, 60000)
        .expect("assert");
    let body = serde_json::json!({
        "id": cred_id,
        "challenge_id": challenge_id,
        "credential": serde_json::to_value(cred).expect("serialise the assertion"),
    })
    .to_string();
    let req = format!(
        "POST /auth/passkeys/delete HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        access,
        body.len(),
        body
    );
    let resp = http_request(&mut guard, &env.socket_path, &req);
    assert_eq!(
        parse_status(&resp),
        200,
        "the assertion authorises the deletion\n{resp}"
    );
}

/// A session ended by logout is refused on the passkey routes themselves, not
/// only at the edge's `/check`: the list route applies the same
/// `sessions_valid_after` gate.
#[test]
fn a_session_revoked_by_logout_is_refused_on_the_passkey_routes() {
    let env = setup_test_env("passkey-revoked-session", &default_passkey_block());
    seed_user_with_code(&env, "alice", "alicepw", "code-1234", 900);
    let mut guard = spawn_server(&env);

    // Sign in with a password and keep both tokens.
    let body = serde_json::json!({ "username": "alice", "password": "alicepw" }).to_string();
    let login = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/login",
        "application/json",
        &body,
    );
    assert_eq!(parse_status(&login), 200, "login failed\n{login}");
    let access = json_body(&login)["access_token"]
        .as_str()
        .expect("the access token")
        .to_string();
    let refresh = json_body(&login)["refresh_token"]
        .as_str()
        .expect("the refresh token")
        .to_string();

    // Cross the wall-clock second so the logout's revocation timestamp is
    // strictly later than the token's `iat`, not a same-second tie.
    std::thread::sleep(std::time::Duration::from_millis(1100));

    // Log out, which revokes every refresh token and ends every session.
    let logout = http_request(
        &mut guard,
        &env.socket_path,
        &format!(
            "POST /auth/logout HTTP/1.1\r\nHost: localhost\r\nCookie: refresh={refresh}\r\nContent-Length: 0\r\n\r\n"
        ),
    );
    assert_eq!(parse_status(&logout), 302, "logout failed\n{logout}");

    // The old session token is refused on the passkey list route.
    let list = http_request(
        &mut guard,
        &env.socket_path,
        &format!(
            "GET /auth/passkeys HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {access}\r\n\r\n"
        ),
    );
    assert_eq!(
        parse_status(&list),
        401,
        "a revoked session must be refused on the passkey routes\n{list}"
    );
}

/// The session register route demands a session: an enrolment code alone is no
/// longer accepted there, because the enrolment flow has its own route.
#[test]
fn the_session_register_route_refuses_a_request_without_a_session() {
    let env = setup_test_env("passkey-register-no-session", &default_passkey_block());
    let mut guard = spawn_server(&env);

    let resp = http_request_with_body(
        &mut guard,
        &env.socket_path,
        "POST",
        "/auth/passkey/register/begin",
        "application/json",
        r#"{"name":"phone"}"#,
    );
    assert_eq!(
        parse_status(&resp),
        401,
        "a register begin with no session is refused\n{resp}"
    );
}
