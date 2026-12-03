//! Tests for `POST /check`, the route that answers the *current* identity.
//!
//! The point of the route is that the answer is the database's, not the
//! token's. `a_role_change_is_seen_without_a_new_token` is the test that proves
//! it: remove the test's ability to read the database and the token's frozen
//! role comes back instead. The answer carries no cache hint, because nothing
//! caches a decision, so a revocation or a role change counts from the next
//! request.

#![allow(
    clippy::disallowed_methods,
    reason = "test code: threads, sleeps and blocking clients drive the service from outside"
)]

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use m6_auth::jwt::{now_secs, AccessClaims, JwtEngine, TokenKind};
use m6_core::testkit::{binary, wait, Service};

const ISSUER: &str = "test.example.com";
/// The audience the test config sets, deliberately a different name from the
/// issuer, so a token that carried the issuer as its audience would fail.
const AUDIENCE: &str = "audience.example.com";

struct TestEnv {
    _temp: tempfile::TempDir,
    site_dir: PathBuf,
    config_path: PathBuf,
    socket_path: PathBuf,
    check_socket_path: PathBuf,
    db_path: PathBuf,
    private_key_path: PathBuf,
    public_key_path: PathBuf,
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

    let (private_pem, public_pem) = generate_test_rsa_keys();
    let private_key_path = key_dir.path().join("auth.pem");
    let public_key_path = key_dir.path().join("auth.pub");
    std::fs::write(&private_key_path, &private_pem).unwrap();
    std::fs::write(&public_key_path, &public_pem).unwrap();

    let db_path = site_dir.join("data/auth.db");
    let config = format!(
        r#"[storage]
path = "{}"

[tokens]
access_ttl  = 900
refresh_ttl = 2592000
issuer      = "{}"
audience    = "{}"

[keys]
private_key = "{}"
public_key  = "{}"
"#,
        db_path.display(),
        ISSUER,
        AUDIENCE,
        private_key_path.display(),
        public_key_path.display(),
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
        private_key_path,
        public_key_path,
        _key_dir: key_dir,
    }
}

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

fn seed_user(env: &TestEnv, username: &str, password: &str) {
    std::fs::create_dir_all(env.db_path.parent().unwrap()).unwrap();
    let db = m6_auth::Db::open(&env.db_path).expect("open db");
    db.user_create_with_cost(username, password, &["user"], 4)
        .expect("create user");
}

/// The access token a real login issues.
fn login(env: &TestEnv, username: &str, password: &str) -> String {
    login_tokens(env, username, password).0
}

/// Both tokens a real login issues.
fn login_tokens(env: &TestEnv, username: &str, password: &str) -> (String, String) {
    let body = format!(r#"{{"username":"{username}","password":"{password}"}}"#);
    let resp = http_request(
        &env.socket_path,
        &format!(
            "POST /auth/login HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        ),
    );
    assert_eq!(parse_status(&resp), 200, "login failed\n{resp}");
    let body = json_body(&resp);
    (
        body["access_token"]
            .as_str()
            .expect("login returned no access token")
            .to_string(),
        body["refresh_token"]
            .as_str()
            .expect("login returned no refresh token")
            .to_string(),
    )
}

/// Claims for a token a test signs itself.
fn claims(issuer: &str, audience: &str, sub: &str) -> AccessClaims {
    let now = now_secs();
    AccessClaims {
        iss: issuer.to_string(),
        aud: audience.to_string(),
        sub: sub.to_string(),
        exp: now + 900,
        iat: now,
        jti: m6_auth::new_token_id(),
        username: "alice".to_string(),
        groups: Vec::new(),
        roles: vec!["user".to_string()],
    }
}

/// A token signed by the service's key with the header `typ` the caller names,
/// so a variant that must be refused is one call from the one that is accepted.
fn signed_with_typ(env: &TestEnv, typ: Option<&str>, claims: &AccessClaims) -> String {
    let private = std::fs::read_to_string(&env.private_key_path).unwrap();
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(private.as_bytes()).expect("private key");
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.typ = typ.map(str::to_string);
    jsonwebtoken::encode(&header, claims, &key).expect("encode")
}

/// A token for `sub`, signed with the service's key, so a test can choose the
/// expiry and the subject. It asserts nothing about the database.
fn mint(env: &TestEnv, sub: &str, username: &str, exp: i64) -> String {
    let private = std::fs::read_to_string(&env.private_key_path).unwrap();
    let public = std::fs::read_to_string(&env.public_key_path).unwrap();
    let engine = JwtEngine::new(&private, &public, ISSUER.to_string(), AUDIENCE.to_string())
        .expect("key pair");
    let mut claims = claims(ISSUER, AUDIENCE, sub);
    claims.username = username.to_string();
    claims.exp = exp;
    engine.encode_access(&claims).expect("encode token")
}

fn check(env: &TestEnv, token: &str) -> String {
    http_request(
        &env.check_socket_path,
        &format!(
            "POST /check HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"
        ),
    )
}

fn http_request(socket_path: &Path, request: &str) -> String {
    let mut stream = UnixStream::connect(socket_path)
        .unwrap_or_else(|e| panic!("connect {:?}: {}", socket_path, e));
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let method = request.split(' ').next().unwrap_or("");
    let resp = m6_core::testkit::read_one(&mut stream, method)
        .unwrap_or_else(|e| panic!("no response within 10s: {e}"));
    String::from_utf8_lossy(&resp).into_owned()
}

fn parse_status(resp: &str) -> u16 {
    resp.split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn json_body(resp: &str) -> serde_json::Value {
    let start = resp.find("\r\n\r\n").map(|i| i + 4).unwrap_or(resp.len());
    serde_json::from_str(&resp[start..]).unwrap_or_else(|e| panic!("no JSON body: {e}\n{resp}"))
}

// ─── Tests ────────────────────────────────────────────────────────────────────

/// The database decides the roles, the token does not.
///
/// The wrong decision this catches: answering with the roles frozen in the
/// token, which would make a role change invisible until the token expires.
#[test]
fn a_role_change_is_seen_without_a_new_token() {
    let env = setup_test_env("check-role-change");
    seed_user(&env, "alice", "correct_pass");
    let _guard = spawn_server(&env);

    let token = login(&env, "alice", "correct_pass");

    // Read the token through its own decoder: it still says `user`.
    let private = std::fs::read_to_string(&env.private_key_path).unwrap();
    let public = std::fs::read_to_string(&env.public_key_path).unwrap();
    let engine =
        JwtEngine::new(&private, &public, ISSUER.to_string(), AUDIENCE.to_string()).unwrap();
    let claims = engine.decode_access(&token).unwrap().1.claims;
    assert_eq!(claims.roles, vec!["user".to_string()]);

    // The database moves to `admin`. No token is minted again.
    let db = m6_auth::Db::open(&env.db_path).unwrap();
    db.user_set_roles("alice", &["admin"]).unwrap();
    drop(db);

    let resp = check(&env, &token);
    assert_eq!(
        parse_status(&resp),
        200,
        "a valid token for a live user was refused\n{resp}"
    );
    let body = json_body(&resp);
    assert_eq!(body["sub"], claims.sub, "the answer names another subject");
    assert_eq!(body["username"], "alice");
    assert_eq!(
        body["roles"],
        serde_json::json!(["admin"]),
        "the answer must be the database's current role, not the token's frozen `user`"
    );
    assert!(
        body.get("ttl_ms").is_none(),
        "the answer must carry no cache hint, because nothing caches a decision: {body}"
    );
    assert_eq!(
        engine.decode_access(&token).unwrap().1.claims.roles,
        vec!["user".to_string()],
        "the token itself must be unchanged, or the test proves nothing"
    );
}

/// A subject with no database row is refused, not described with no roles.
#[test]
fn an_unknown_subject_is_401() {
    let env = setup_test_env("check-unknown");
    let _guard = spawn_server(&env);

    let token = mint(&env, "no-such-user-id", "nobody", now_secs() + 900);
    let resp = check(&env, &token);
    assert_eq!(parse_status(&resp), 401, "expected 401\n{resp}");
    assert_eq!(json_body(&resp)["error"], "unauthorised");
}

/// A deleted user is a revoked user: 401, not a 200 with `"roles":[]`.
#[test]
fn a_deleted_user_is_401() {
    let env = setup_test_env("check-deleted");
    seed_user(&env, "carol", "correct_pass");
    let _guard = spawn_server(&env);
    let token = login(&env, "carol", "correct_pass");

    let db = m6_auth::Db::open(&env.db_path).unwrap();
    db.user_delete("carol").unwrap();
    drop(db);

    let resp = check(&env, &token);
    assert_eq!(
        parse_status(&resp),
        401,
        "a deleted user must not be answered with an identity\n{resp}"
    );
    assert_eq!(json_body(&resp)["error"], "unauthorised");
}

/// A session token whose `iat` is older than the user's `sessions_valid_after`
/// is refused. A logout, a password change and `sessions revoke-all` bump that
/// timestamp, which is what ends a stolen session cookie without rotating the
/// signing key.
#[test]
fn a_session_token_minted_before_the_revocation_timestamp_is_401() {
    let env = setup_test_env("check-revoked");
    seed_user(&env, "alice", "correct_pass");
    let _guard = spawn_server(&env);

    let user_id = {
        let db = m6_auth::Db::open(&env.db_path).expect("open db");
        db.user_get("alice").expect("get").expect("alice exists").id
    };
    // A token minted ten seconds ago, as a stolen session cookie would be.
    let mut stolen = claims(ISSUER, AUDIENCE, &user_id);
    stolen.iat = now_secs() - 10;
    let token = signed_with_typ(&env, Some(TokenKind::Access.typ()), &stolen);

    // The logout / password-change / revoke-all gesture.
    {
        let db = m6_auth::Db::open(&env.db_path).expect("open db");
        db.sessions_revoke_for_user(&user_id).expect("revoke");
    }

    let resp = check(&env, &token);
    assert_eq!(
        parse_status(&resp),
        401,
        "a session minted before the revocation must be refused\n{resp}"
    );
    assert_eq!(json_body(&resp)["error"], "unauthorised");
}

/// A real logout ends the session: the access token a login issued is refused
/// at `/check` afterwards. The one-second sleep crosses the wall-clock second
/// boundary, so the logout's timestamp is strictly later than the token's
/// `iat` and the comparison is not a same-second tie.
#[test]
fn a_logout_ends_the_session_cookie() {
    let env = setup_test_env("check-logout");
    seed_user(&env, "bob", "correct_pass");
    let _guard = spawn_server(&env);

    let (access, refresh) = login_tokens(&env, "bob", "correct_pass");
    std::thread::sleep(std::time::Duration::from_millis(1100));

    let logout = http_request(
        &env.socket_path,
        &format!(
            "POST /auth/logout HTTP/1.1\r\nHost: localhost\r\nCookie: refresh={refresh}\r\nContent-Length: 0\r\n\r\n"
        ),
    );
    assert_eq!(parse_status(&logout), 302, "logout failed\n{logout}");

    let resp = check(&env, &access);
    assert_eq!(
        parse_status(&resp),
        401,
        "the session cookie must be refused after logout\n{resp}"
    );
}

/// A missing credential is refused, and never reaches the database.
#[test]
fn a_missing_credential_is_401() {
    let env = setup_test_env("check-no-credential");
    let _guard = spawn_server(&env);

    let resp = http_request(
        &env.check_socket_path,
        "POST /check HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
    );
    assert_eq!(parse_status(&resp), 401, "expected 401\n{resp}");
}

/// A check-only process decodes a token with the public key alone.
///
/// The wrong outcome this catches: the check side reads the private key it
/// never uses, so a deployment cannot deliver only the public key to the
/// process that parses a client token on every protected request.
#[test]
fn a_check_only_process_needs_only_the_public_key() {
    let env = setup_test_env("check-only-public-key");
    seed_user(&env, "dave", "correct_pass");
    let id = {
        let db = m6_auth::Db::open(&env.db_path).expect("open db");
        db.user_get("dave").expect("get").expect("dave exists").id
    };
    // Signed before the file is removed, as the deployment's login side signs.
    let token = mint(&env, &id, "dave", now_secs() + 900);
    std::fs::remove_file(&env.private_key_path).expect("remove the private key");

    let mut cmd = Command::new(binary("m6-auth-server"));
    cmd.arg(&env.site_dir)
        .arg(&env.config_path)
        .env("M6_SOCKET_OVERRIDE", &env.socket_path)
        .env("M6_CHECK_SOCKET_OVERRIDE", &env.check_socket_path)
        .arg("--check-only");
    let mut svc = Service::spawn("m6-auth-server", &mut cmd);
    svc.wait_for_path(&env.check_socket_path, m6_core::testkit::STARTUP_BOUND);
    svc.wait_for_started(m6_core::testkit::STARTUP_BOUND);
    assert!(
        !env.private_key_path.exists(),
        "the test's private key is still there, so this proves nothing"
    );

    let resp = check(&env, &token);
    assert_eq!(
        parse_status(&resp),
        200,
        "the check-only process could not decode with the public key alone\n{resp}"
    );
    assert_eq!(json_body(&resp)["username"], "dave");

    let status = svc.terminate(m6_core::testkit::STARTUP_BOUND);
    assert!(
        status.success(),
        "the check-only process should exit 0 on SIGTERM, got {status}\n--- output ---\n{}",
        svc.output()
    );
}

// ─── The claim rules at the check route ──────────────────────────────────────
//
// Each refusal below sits beside a 200 positive control, because a route that
// refused everything would pass a refusal-only test.

/// The token a login mints carries the configured audience and the access
/// token's `typ`, and its `jti` is not empty.
#[test]
fn the_access_token_carries_the_configured_audience_and_kind() {
    let env = setup_test_env("check-audience");
    seed_user(&env, "alice", "correct_pass");
    let _guard = spawn_server(&env);

    let token = login(&env, "alice", "correct_pass");
    let public = std::fs::read_to_string(&env.public_key_path).unwrap();
    let engine =
        JwtEngine::verify_only(&public, ISSUER.to_string(), AUDIENCE.to_string()).expect("engine");
    let (kind, data) = engine.decode_access(&token).expect("the token verifies");
    assert_eq!(kind, TokenKind::Access);
    assert_eq!(
        data.header.typ.as_deref(),
        Some("at+jwt"),
        "the access token's typ is not at+jwt"
    );
    assert_eq!(
        data.claims.aud, AUDIENCE,
        "the token's aud is not the configured audience"
    );
    assert_ne!(data.claims.aud, ISSUER, "the token's aud is the issuer");
    assert!(!data.claims.jti.is_empty(), "the token has no jti");
}

/// A token with no `typ` header is refused.
#[test]
fn a_token_without_typ_is_inactive() {
    let env = setup_test_env("check-no-typ");
    seed_user(&env, "alice", "correct_pass");
    let _guard = spawn_server(&env);

    assert_eq!(
        parse_status(&check(&env, &login(&env, "alice", "correct_pass"))),
        200,
        "the positive control was refused"
    );
    let bad = signed_with_typ(&env, None, &claims(ISSUER, AUDIENCE, "alice"));
    let resp = check(&env, &bad);
    assert_eq!(
        parse_status(&resp),
        401,
        "a token with no typ was accepted\n{resp}"
    );
}

/// The library's default `typ: JWT` is refused.
#[test]
fn a_token_with_typ_jwt_is_inactive() {
    let env = setup_test_env("check-typ-jwt");
    seed_user(&env, "alice", "correct_pass");
    let _guard = spawn_server(&env);

    assert_eq!(
        parse_status(&check(&env, &login(&env, "alice", "correct_pass"))),
        200,
        "the positive control was refused"
    );
    let bad = signed_with_typ(&env, Some("JWT"), &claims(ISSUER, AUDIENCE, "alice"));
    let resp = check(&env, &bad);
    assert_eq!(
        parse_status(&resp),
        401,
        "a token with typ JWT was accepted\n{resp}"
    );
}

/// A refresh token is refused at the check route, before its claims are read.
#[test]
fn a_refresh_token_is_inactive() {
    let env = setup_test_env("check-refresh-token");
    seed_user(&env, "alice", "correct_pass");
    let _guard = spawn_server(&env);

    let (access, refresh) = login_tokens(&env, "alice", "correct_pass");
    assert_eq!(
        parse_status(&check(&env, &access)),
        200,
        "the positive control was refused"
    );
    let resp = check(&env, &refresh);
    assert_eq!(
        parse_status(&resp),
        401,
        "a refresh token was accepted as an access token\n{resp}"
    );
}

/// A token minted for another audience is refused even though the signing key
/// verifies it.
#[test]
fn a_token_for_another_audience_is_inactive() {
    let env = setup_test_env("check-other-audience");
    seed_user(&env, "alice", "correct_pass");
    let _guard = spawn_server(&env);

    assert_eq!(
        parse_status(&check(&env, &login(&env, "alice", "correct_pass"))),
        200,
        "the positive control was refused"
    );
    let bad = signed_with_typ(
        &env,
        Some("at+jwt"),
        &claims(ISSUER, "other.example.com", "alice"),
    );
    let resp = check(&env, &bad);
    assert_eq!(
        parse_status(&resp),
        401,
        "a token for another audience was accepted\n{resp}"
    );
}

/// Two logins of one user carry two ids, so a `jti` names one mint.
#[test]
fn two_mints_carry_different_jti() {
    let env = setup_test_env("check-jti");
    seed_user(&env, "alice", "correct_pass");
    let _guard = spawn_server(&env);

    let first = login(&env, "alice", "correct_pass");
    let second = login(&env, "alice", "correct_pass");
    let public = std::fs::read_to_string(&env.public_key_path).unwrap();
    let engine =
        JwtEngine::verify_only(&public, ISSUER.to_string(), AUDIENCE.to_string()).expect("engine");
    let first = engine
        .decode_access(&first)
        .expect("first decodes")
        .1
        .claims;
    let second = engine
        .decode_access(&second)
        .expect("second decodes")
        .1
        .claims;
    assert!(!first.jti.is_empty(), "the first mint has no jti");
    assert!(!second.jti.is_empty(), "the second mint has no jti");
    assert_ne!(first.jti, second.jti, "two mints carried the same jti");
}

/// The answer keeps the v0 shape at this step: the four identity members and
/// nothing else.
#[test]
fn the_check_answer_keeps_the_v0_shape() {
    let env = setup_test_env("check-v0-shape");
    seed_user(&env, "alice", "correct_pass");
    let _guard = spawn_server(&env);

    let resp = check(&env, &login(&env, "alice", "correct_pass"));
    assert_eq!(parse_status(&resp), 200, "{resp}");
    let body = json_body(&resp);
    let object = body.as_object().expect("a JSON object");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["groups", "roles", "sub", "username"],
        "the check answer gained or lost a member: {body}"
    );
}

// ─── API tokens ──────────────────────────────────────────────────────────────

/// Revoking an API token ends it at the next check. The check route reads the
/// `api_tokens` table for an API token, so a deleted row is a 401 rather than
/// a token that stays valid until its expiry.
#[test]
fn a_revoked_api_token_is_401() {
    let env = setup_test_env("check-api-revoke");
    seed_user(&env, "alice", "correct_pass");
    let _guard = spawn_server(&env);

    let alice_id = {
        let db = m6_auth::Db::open(&env.db_path).expect("open db");
        db.user_get("alice").expect("get").expect("alice exists").id
    };

    // Mint an API token and store its hash the way `token create` does.
    let token = signed_with_typ(
        &env,
        Some("m6-api+jwt"),
        &claims(ISSUER, AUDIENCE, &alice_id),
    );
    let token_hash = m6_auth::jwt::hash_token(&token);
    let stored = {
        let db = m6_auth::Db::open(&env.db_path).expect("open db");
        db.api_token_create(
            &alice_id,
            "alice",
            "publisher",
            &token_hash,
            now_secs() + 900,
        )
        .expect("store the API token")
    };

    // The positive control: a live API token verifies.
    let resp = check(&env, &token);
    assert_eq!(
        parse_status(&resp),
        200,
        "a live API token was refused before the revoke\n{resp}"
    );

    // Revoke, then the same token is refused.
    {
        let db = m6_auth::Db::open(&env.db_path).expect("open db");
        db.api_token_revoke(&stored.id)
            .expect("revoke the API token");
    }
    let resp = check(&env, &token);
    assert_eq!(
        parse_status(&resp),
        401,
        "a revoked API token must be refused at the check\n{resp}"
    );
    assert_eq!(json_body(&resp)["error"], "unauthorised");
}
