use std::cell::RefCell;

use base64::Engine as _;
use m6_auth::webauthn::{
    Passkey, PublicKeyCredential, RegisterPublicKeyCredential, Webauthn as WebauthnEngine,
};
use m6_auth::{AuthError, Db, LOG_USERNAME_MAX_CHARS};
use m6_core::http::{combined_cookie_header, is_cross_site_post, RawRequest, RawResponse};
// Form parsing, percent coding and cookie lookup are core's. This file had its
// own of each; `url_decode` in particular was a second copy of the Latin-1
// defect that reached production through a contact form, and it had to be
// found and fixed twice. That is the argument for consolidating, so they are
// gone rather than merely correct.
use m6_core::log::{clean_log_field, info, warn};
use m6_core::request::{cookie, parse_form_body, parse_query_string, url_encode_path};

use crate::challenge::ChallengeState;
use crate::jwt::{hash_token, now_secs, AccessClaims, RefreshClaims, TokenKind};
use crate::keys::KeyMaterial;
use crate::rate_limit::RateLimiter;

/// The signing keys, token lifetimes and login throttle the loop owns.
pub struct AppState {
    pub keys: KeyMaterial,
    pub access_ttl: u64,
    pub refresh_ttl: u64,
    pub issuer: String,
    /// The deployment every minted token is for. It travels in each token's
    /// `aud`, and a token for another audience is refused at the check route.
    pub audience: String,
    /// The `[routes] prefix`: the login routes answer under it, and the refresh
    /// cookie is scoped to `{prefix}/refresh`.
    pub prefix: String,
    /// The `[routes] login_page`: a failed login and a failed browser refresh
    /// redirect here.
    pub login_page: String,
    /// The `[routes] change_password_page`: a login whose account must change
    /// its password first redirects here, and a browser whose session must
    /// change its password is sent here by the edge.
    pub change_password_page: String,
    /// The `[password] min_password_length`, in characters.
    pub min_password_length: u32,
    /// Borrowed only for the length of one call. The loop is one thread, and no
    /// borrow is held across a call that returns to it, so a borrow cannot fail
    /// at run time.
    pub rate_limiter: RefCell<RateLimiter>,
    /// The growing per-account delay: the first failed password locks the
    /// account for `account_delay_initial_secs`, and each further consecutive
    /// failure doubles it up to `account_delay_max_secs`. Keyed by username in
    /// the auth database, so a restart forgets nothing, unlike the per-IP
    /// budget above.
    pub account_delay_initial_secs: u64,
    pub account_delay_max_secs: u64,
    /// The seconds a refresh token already rotated may be presented again and
    /// still be answered with fresh tokens instead of judged reuse.
    pub refresh_reuse_grace_secs: u64,
    /// The WebAuthn ceremony engine, `None` when the config names no
    /// `[passkey]` section, in which case the passkey routes answer 404.
    pub webauthn: Option<WebauthnEngine>,
    /// Outstanding ceremonies, single-use, expiring and capped.
    pub challenges: RefCell<crate::challenge::ChallengeStore>,
    /// `[passkey] passwordless`: refuse a password login when set.
    pub passwordless: bool,
}

// The handlers are reached by route: `Site` matches the path and the method,
// and the loop's one `match` calls the wrapper for the route's index.
// The wrappers exist so the handler functions themselves stay private and
// unchanged -- they are the security-carrying part of this service, and a
// migration is the wrong time to touch them.

/// A request the loop must try again once the database's lock is free.
#[derive(Debug)]
pub struct Busy {
    /// The user a login verified before its refresh-token write met the lock,
    /// so the retry skips bcrypt. Empty on every other route.
    pub verified: Option<m6_auth::User>,
}

pub fn dispatch_login(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
    verified: Option<&m6_auth::User>,
) -> Result<RawResponse, Busy> {
    handle_login(req, state, db, peer_ip, verified)
}

pub fn dispatch_refresh(req: &RawRequest, state: &AppState, db: &Db) -> Result<RawResponse, Busy> {
    handle_refresh(req, state, db)
}

/// The browser's GET on the refresh path: a redirect the edge issued when a
/// session expired but a refresh cookie was still present. It reads the
/// refresh cookie, mints a new session cookie and returns to `next`.
pub fn dispatch_refresh_browser(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
) -> Result<RawResponse, Busy> {
    handle_refresh_browser(req, state, db)
}

pub fn dispatch_logout(req: &RawRequest, state: &AppState, db: &Db) -> Result<RawResponse, Busy> {
    handle_logout(req, state, db)
}

pub fn dispatch_public_key(state: &AppState) -> RawResponse {
    handle_public_key(state)
}

pub fn dispatch_check(req: &RawRequest, state: &AppState, db: &Db) -> RawResponse {
    handle_check(req, state, db)
}

pub fn dispatch_password(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    handle_password(req, state, db, peer_ip)
}

pub fn dispatch_passkey_register_begin(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    handle_passkey_register_begin(req, state, db, peer_ip)
}

pub fn dispatch_passkey_register_finish(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    handle_passkey_register_finish(req, state, db, peer_ip)
}

pub fn dispatch_passkey_enrol_begin(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    handle_passkey_enrol_begin(req, state, db, peer_ip)
}

/// The enrolment finish is the same ceremony completion as the session
/// register finish: both consume a `Register` challenge and store the
/// credential, so the two routes share one handler.
pub fn dispatch_passkey_enrol_finish(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    handle_passkey_register_finish(req, state, db, peer_ip)
}

pub fn dispatch_passkey_authenticate_begin(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    handle_passkey_authenticate_begin(req, state, db, peer_ip)
}

pub fn dispatch_passkey_authenticate_finish(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    handle_passkey_authenticate_finish(req, state, db, peer_ip)
}

pub fn dispatch_passkeys_list(req: &RawRequest, state: &AppState, db: &Db) -> RawResponse {
    handle_passkeys_list(req, state, db)
}

pub fn dispatch_passkeys_delete(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    handle_passkeys_delete(req, state, db, peer_ip)
}

// ─── POST /auth/login ─────────────────────────────────────────────────────────

fn handle_login(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
    verified: Option<&m6_auth::User>,
) -> Result<RawResponse, Busy> {
    // A cross-site form post is refused before any work, behind the SameSite
    // cookie rule. An older client that sends neither header is allowed.
    if is_cross_site(req) {
        return Ok(forbidden());
    }
    // `[passkey] passwordless` removes the password route: the endpoint is then
    // absent, so a password login is refused before any check runs.
    if state.passwordless {
        return Ok(RawResponse::new(404));
    }
    let ct = req.content_type().unwrap_or("").to_ascii_lowercase();
    let is_form = ct.contains("application/x-www-form-urlencoded");
    let is_json = ct.contains("application/json");

    // Rate limiting (applied regardless of content type).
    //
    // A read, not a read-and-increment. The counter now moves only when a
    // password was actually wrong, so a caller that always succeeds is never
    // throttled. See `rate_limit::RateLimiter` for what counting successes cost.
    {
        let rl = state.rate_limiter.borrow();
        if rl.is_blocked(peer_ip) {
            warn!(ip = %peer_ip, "rate limit exceeded on login");
            // The wait comes from the limiter's window, not a constant, so a
            // client is told a value it can act on. The floor of one second
            // covers the window ending between the check and this read.
            let retry_after = rl.retry_after_secs(peer_ip).max(1).to_string();
            return Ok(rate_limited_response(is_json, &retry_after));
        }
    }

    if is_json {
        handle_login_json(req, state, db, peer_ip, verified)
    } else if is_form {
        handle_login_form(req, state, db, peer_ip, verified)
    } else {
        // Default to form handling for unknown content types
        handle_login_form(req, state, db, peer_ip, verified)
    }
}

/// Count a wrong password against the address's budget.
fn note_login_failure(state: &AppState, peer_ip: &str) {
    state.rate_limiter.borrow_mut().record_failure(peer_ip);
}

/// Forget the address's failures after a correct password.
fn note_login_success(state: &AppState, peer_ip: &str) {
    state.rate_limiter.borrow_mut().clear(peer_ip);
}

/// Record a wrong password against both limits: the per-IP budget and the
/// account lock. The login route and the password route share this, so the two
/// cannot drift apart on what a failure counts.
///
/// The failure that reaches the maximum locks the account, and that one event
/// gets its own log line.
fn record_password_failure(
    state: &AppState,
    db: &Db,
    username: &str,
    peer_ip: &str,
) -> Result<(), m6_auth::AuthError> {
    note_login_failure(state, peer_ip);
    let lock = db.account_lock_record_failure(
        username,
        state.account_delay_initial_secs,
        state.account_delay_max_secs,
    )?;
    if lock.is_locked(now_secs()) {
        warn!(
            username = clean_log_field(username, LOG_USERNAME_MAX_CHARS),
            ip = %peer_ip,
            delay_secs = lock.locked_until - now_secs(),
            "account locked"
        );
    }
    Ok(())
}

/// Clear a correct password against both limits: the per-IP budget and the
/// account lock. The three success paths share this, so the clear cannot drift
/// apart from the record either.
fn note_password_success(
    state: &AppState,
    db: &Db,
    username: &str,
    peer_ip: &str,
) -> Result<(), LoginFailure> {
    note_login_success(state, peer_ip);
    if let Err(e) = db.account_lock_clear(username) {
        if e.is_busy() {
            return Err(LoginFailure::Busy);
        }
        warn!(error = %e, "failed to clear the account lock");
        return Err(LoginFailure::Response(internal_error()));
    }
    Ok(())
}

/// Log one failed password. The username is written only when it names a real
/// account, so a password typed into the username box by mistake, or a probe
/// for usernames, never reaches the log as a value.
fn log_login_failure(peer_ip: &str, username: &str, known_user: bool) {
    if known_user {
        warn!(
            ip = %peer_ip,
            username = clean_log_field(username, LOG_USERNAME_MAX_CHARS),
            known_user = true,
            reason = "invalid_credentials",
            "login failure"
        );
    } else {
        warn!(
            ip = %peer_ip,
            known_user = false,
            reason = "invalid_credentials",
            "login failure"
        );
    }
}

/// The 429 a blocked address answers, shaped by the request's content type.
fn rate_limited_response(is_json: bool, retry_after: &str) -> RawResponse {
    if is_json {
        RawResponse::new(429)
            .header("Retry-After", retry_after)
            .content_type("application/json")
            .body(r#"{"error":"rate_limited"}"#)
    } else {
        RawResponse::new(429)
            .header("Retry-After", retry_after)
            .body("Too Many Requests")
    }
}

fn form_field<'a>(fields: &'a [(String, String)], key: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

use m6_core::is_same_origin_path;

fn validate_next(next: Option<&str>) -> String {
    match next {
        Some(n) if is_same_origin_path(n) => n.to_string(),
        _ => "/".to_string(),
    }
}

/// What the login sequence shared by the form and JSON handlers did.
enum LoginOutcome {
    /// The password was right and both tokens were issued. The bool is the
    /// user's `must_change_password` flag, so the form handler can send the
    /// browser to the change page first.
    Tokens(String, String, bool),
    /// No user has that password, or the username does not exist.
    InvalidCredentials,
    /// The database is locked. The user is the one the attempt verified, so the
    /// loop's retry skips bcrypt.
    Busy(Option<m6_auth::User>),
    /// The answer the sequence built for a failure that is not a lock.
    Response(RawResponse),
}

/// Take the user a retry already verified, or verify the password, then finish
/// the login. The form and JSON handlers keep only their own parse and answer.
fn verified_login(
    state: &AppState,
    db: &Db,
    username: &str,
    password: &str,
    peer_ip: &str,
    verified: Option<&m6_auth::User>,
) -> LoginOutcome {
    // The user a first attempt verified, kept for the loop when the token store
    // meets a lock. Empty on a retry, which already holds it.
    let mut verified_here: Option<m6_auth::User> = None;
    let user: &m6_auth::User = match verified {
        Some(user) => user,
        None => {
            // The account lock, checked before the password verify. A locked
            // account answers exactly like a wrong password, so the lock state
            // is never revealed, and the check burns one bcrypt verify so the
            // response time matches a wrong password's too.
            match account_lock_check(state, db, username, password, peer_ip) {
                Ok(true) => return LoginOutcome::InvalidCredentials,
                Ok(false) => {}
                Err(e) if e.is_busy() => return LoginOutcome::Busy(None),
                Err(e) => {
                    warn!(error = %e, "db error checking the account lock");
                    return LoginOutcome::Response(internal_error());
                }
            }
            match db.user_verify_password(username, password) {
                Ok(Some(u)) => &*verified_here.insert(u),
                Ok(None) => {
                    // The log names whether the username is a real account; the
                    // answer stays the same either way, so the distinction is
                    // never revealed to the client.
                    let known_user = match db.user_exists(username) {
                        Ok(known) => known,
                        Err(e) if e.is_busy() => return LoginOutcome::Busy(None),
                        Err(e) => {
                            warn!(error = %e, "db error checking whether the user exists");
                            return LoginOutcome::Response(internal_error());
                        }
                    };
                    log_login_failure(peer_ip, username, known_user);
                    match record_password_failure(state, db, username, peer_ip) {
                        Ok(()) => {}
                        Err(e) if e.is_busy() => return LoginOutcome::Busy(None),
                        Err(e) => {
                            warn!(error = %e, "db error recording the login failure");
                            return LoginOutcome::Response(internal_error());
                        }
                    }
                    return LoginOutcome::InvalidCredentials;
                }
                Err(e) if e.is_busy() => return LoginOutcome::Busy(None),
                Err(e) => {
                    warn!(error = %e, "db error on login");
                    return LoginOutcome::Response(internal_error());
                }
            }
        }
    };

    // A correct login always issues a normal session and refresh token, even
    // when the account must change its password first. The flag is carried to
    // the form handler, which sends a forced-change browser to the change page
    // rather than to `next`, and `/check` gates every other protected route on
    // it until the change clears the flag.
    let must_change = user.must_change_password;
    match finish_login(state, db, user, peer_ip) {
        Ok((access_jwt, refresh_jwt)) => LoginOutcome::Tokens(access_jwt, refresh_jwt, must_change),
        Err(LoginFailure::Busy) => LoginOutcome::Busy(verified_here),
        Err(LoginFailure::Response(resp)) => LoginOutcome::Response(resp),
    }
}

/// Whether `username`'s account is currently locked. A locked account answers
/// like a wrong password, so this burns one bcrypt verify to keep the response
/// time equal to a wrong password's, and the caller returns
/// `InvalidCredentials` rather than a distinct "locked" answer.
///
/// A failure against a locked account is still recorded, the same way a wrong
/// password on an unlocked account is: the growing delay must be able to reach
/// its cap, which it cannot if the lock check refuses the attempt before
/// anything is recorded.
fn account_lock_check(
    state: &AppState,
    db: &Db,
    username: &str,
    password: &str,
    peer_ip: &str,
) -> Result<bool, m6_auth::AuthError> {
    if username.is_empty() {
        return Ok(false);
    }
    let lock = db.account_lock_status(username)?;
    if lock.is_locked(now_secs()) {
        // Mirror the wrong-password and missing-user paths, which each run one
        // bcrypt verify before answering `InvalidCredentials`.
        let _ = db.user_verify_password(username, password)?;
        warn!(
            username = clean_log_field(username, LOG_USERNAME_MAX_CHARS),
            ip = %peer_ip,
            "login refused, account locked"
        );
        record_password_failure(state, db, username, peer_ip)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

fn handle_login_form(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
    verified: Option<&m6_auth::User>,
) -> Result<RawResponse, Busy> {
    let fields = parse_form_body(&req.body);
    let username = form_field(&fields, "username").unwrap_or("");
    let password = form_field(&fields, "password").unwrap_or("");
    let next_raw = form_field(&fields, "next");
    let next = validate_next(next_raw);

    match verified_login(state, db, username, password, peer_ip, verified) {
        LoginOutcome::Tokens(access_jwt, refresh_jwt, must_change) => {
            let session_cookie = format!(
                "session={}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={}",
                access_jwt, state.access_ttl
            );
            // `Path={prefix}` rather than `Path={prefix}/refresh`: the browser
            // sends the cookie to every route under the prefix, so a logout at
            // `{prefix}/logout` receives it and can revoke the row it names.
            // The cookie's own path never appeared in a request, so this
            // change moves no behaviour other than the logout revoke.
            let refresh_cookie = format!(
                "refresh={}; HttpOnly; Secure; SameSite=Lax; Path={}; Max-Age={}",
                refresh_jwt, state.prefix, state.refresh_ttl
            );

            // A forced change sends the browser to the change page, with the
            // original `next` carried so the change can return there. A normal
            // login goes straight to `next`. Both are encoded the same way the
            // failure path encodes `next`, so neither writes a raw redirect
            // target.
            let location = if must_change {
                format!(
                    "{}?next={}",
                    state.change_password_page,
                    url_encode_path(&next)
                )
            } else {
                url_encode_path(&next)
            };
            Ok(RawResponse::new(302)
                .header("Location", location)
                .header("Set-Cookie", session_cookie)
                .header("Set-Cookie", refresh_cookie))
        }
        LoginOutcome::InvalidCredentials => {
            let next_enc = url_encode_path(&next);
            Ok(RawResponse::new(302).header(
                "Location",
                format!("{}?error=invalid&next={}", state.login_page, next_enc),
            ))
        }
        LoginOutcome::Busy(verified) => Err(Busy { verified }),
        LoginOutcome::Response(resp) => Ok(resp),
    }
}

fn handle_login_json(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
    verified: Option<&m6_auth::User>,
) -> Result<RawResponse, Busy> {
    #[derive(serde::Deserialize)]
    struct LoginReq {
        username: String,
        password: String,
    }

    let body: LoginReq = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => {
            return Ok(RawResponse::new(400)
                .content_type("application/json")
                .body(r#"{"error":"bad_request"}"#))
        }
    };

    match verified_login(state, db, &body.username, &body.password, peer_ip, verified) {
        LoginOutcome::Tokens(access_jwt, refresh_jwt, _) => {
            // A forced change issues the normal tokens too: the flag shows up
            // as a 403 `password_change_required` at `/check` on every route
            // but the change page, so an API client reads it there.
            let resp_body = serde_json::json!({
                "access_token":  access_jwt,
                "refresh_token": refresh_jwt,
                "expires_in":    state.access_ttl,
            });

            Ok(RawResponse::new(200)
                .content_type("application/json")
                .body(resp_body.to_string()))
        }
        LoginOutcome::InvalidCredentials => Ok(RawResponse::new(401)
            .content_type("application/json")
            .body(r#"{"error":"invalid_credentials"}"#)),
        LoginOutcome::Busy(verified) => Err(Busy { verified }),
        LoginOutcome::Response(resp) => Ok(resp),
    }
}

// ─── POST /auth/refresh ───────────────────────────────────────────────────────

fn handle_refresh(req: &RawRequest, state: &AppState, db: &Db) -> Result<RawResponse, Busy> {
    let ct = req.content_type().unwrap_or("").to_ascii_lowercase();
    let is_json = ct.contains("application/json");

    if is_json {
        handle_refresh_json(req, state, db)
    } else {
        handle_refresh_browser(req, state, db)
    }
}

fn handle_refresh_browser(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
) -> Result<RawResponse, Busy> {
    let token = match all_cookies(req)
        .as_deref()
        .and_then(|h| cookie(h, "refresh"))
        .map(|v| v.to_string())
    {
        Some(t) => t,
        None => return Ok(RawResponse::new(302).header("Location", state.login_page.as_str())),
    };

    match do_refresh(state, db, &token) {
        Ok((access_jwt, refresh_jwt, user_id)) => {
            info!(user_id = %user_id, "token refresh");
            // The edge sends the browser here with `?next=<path>`, the page it
            // was trying to reach. A refresh with no `next` falls back to the
            // `Referer`, the same predicate the old POST path used, so a
            // browser POST refresh still returns to the page it came from.
            // Both go through `validate_next`, which applies the same
            // same-origin predicate the login `next` uses, so this redirect
            // cannot leave the origin either.
            let fields = req
                .query
                .as_deref()
                .map(parse_query_string)
                .unwrap_or_default();
            let next = form_field(&fields, "next");
            let location = if next.is_some() {
                validate_next(next)
            } else {
                validate_next(req.header("referer"))
            };

            let session_cookie = format!(
                "session={}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={}",
                access_jwt, state.access_ttl
            );
            let refresh_cookie = format!(
                "refresh={}; HttpOnly; Secure; SameSite=Lax; Path={}; Max-Age={}",
                refresh_jwt, state.prefix, state.refresh_ttl
            );
            Ok(RawResponse::new(302)
                .header("Location", location)
                .header("Set-Cookie", session_cookie)
                .header("Set-Cookie", refresh_cookie))
        }
        Err(e) if is_busy(&e) => Err(Busy { verified: None }),
        Err(_) => Ok(RawResponse::new(302).header("Location", state.login_page.as_str())),
    }
}

fn handle_refresh_json(req: &RawRequest, state: &AppState, db: &Db) -> Result<RawResponse, Busy> {
    #[derive(serde::Deserialize)]
    struct RefreshReq {
        refresh_token: String,
    }

    let body: RefreshReq = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => {
            return Ok(RawResponse::new(400)
                .content_type("application/json")
                .body(r#"{"error":"bad_request"}"#))
        }
    };

    match do_refresh(state, db, &body.refresh_token) {
        Ok((access_jwt, refresh_jwt, user_id)) => {
            info!(user_id = %user_id, "token refresh");
            let resp_body = serde_json::json!({
                "access_token": access_jwt,
                "refresh_token": refresh_jwt,
                "expires_in":   state.access_ttl,
            });
            Ok(RawResponse::new(200)
                .content_type("application/json")
                .body(resp_body.to_string()))
        }
        Err(e) if is_busy(&e) => Err(Busy { verified: None }),
        Err(_) => Ok(RawResponse::new(401)
            .content_type("application/json")
            .body(r#"{"error":"invalid_token"}"#)),
    }
}

/// Whether a refresh's `anyhow` error wraps a locked-database `AuthError`.
/// `do_refresh`'s `?` passes the `AuthError` through unchanged.
fn is_busy(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<AuthError>()
        .is_some_and(AuthError::is_busy)
}

fn do_refresh(state: &AppState, db: &Db, token: &str) -> anyhow::Result<(String, String, String)> {
    // A refresh token is an opaque secret, verified by its stored hash alone.
    // The hash row carries revocation (a revoked token has no row), expiry
    // (`expires_at`) and now reuse (`used`). A JWT signature check against the
    // current key would reject every token minted before a rotation, because
    // only the current key is held. See `keys.rs` for the rotation semantics.
    let token_hash = hash_token(token);
    let (user_id, used, rotated_at) = db
        .refresh_token_get(&token_hash)?
        .ok_or_else(|| anyhow::anyhow!("token not found or expired"))?;

    // Presenting a refresh token that was already rotated is the reuse signal:
    // every refresh token of this user is revoked, so a stolen token cannot
    // keep minting sessions after its legitimate owner has refreshed. Two tabs
    // that expired at once present the same token within the short grace
    // window: that is a race, not theft, so the second is answered with fresh
    // tokens instead of being signed out.
    if used {
        let now = now_secs();
        if rotated_at > 0 && now.saturating_sub(rotated_at) < state.refresh_reuse_grace_secs as i64
        {
            let user = db
                .user_get_by_id(&user_id)?
                .ok_or_else(|| anyhow::anyhow!("user not found"))?;
            let (access_jwt, refresh_jwt) =
                issue_tokens(state, &user.id, &user.username, &user.groups, &user.roles)?;
            let new_hash = hash_token(&refresh_jwt);
            db.refresh_token_store(&user.id, &new_hash, now + state.refresh_ttl as i64)?;
            info!(user_id = %user_id, "token refresh within the reuse grace window");
            return Ok((access_jwt, refresh_jwt, user.id));
        }
        warn!(user_id = %user_id, "refresh token reuse: revoking the user's refresh tokens");
        db.refresh_tokens_revoke_all(&user_id)?;
        return Err(anyhow::anyhow!("refresh token reuse"));
    }

    // Load user to get fresh groups/roles.
    let user = db
        .user_get_by_id(&user_id)?
        .ok_or_else(|| anyhow::anyhow!("user not found"))?;

    // Rotate: mint a new access and a new refresh token, store the replacement
    // and mark the presented one used.
    let (access_jwt, refresh_jwt) =
        issue_tokens(state, &user.id, &user.username, &user.groups, &user.roles)?;
    let new_hash = hash_token(&refresh_jwt);
    let now = now_secs();
    db.refresh_token_rotate(
        &token_hash,
        &new_hash,
        &user.id,
        now + state.refresh_ttl as i64,
    )?;
    Ok((access_jwt, refresh_jwt, user.id))
}

// ─── POST /auth/logout ────────────────────────────────────────────────────────

fn handle_logout(req: &RawRequest, state: &AppState, db: &Db) -> Result<RawResponse, Busy> {
    // A cross-site form post to logout is refused, behind the SameSite cookie
    // rule. An older client that sends neither header is allowed.
    if is_cross_site(req) {
        return Ok(forbidden());
    }
    let is_api = req
        .header("authorization")
        .map(|v| v.to_ascii_lowercase().starts_with("bearer "))
        .unwrap_or(false);

    if is_api {
        handle_logout_api(req, state, db)
    } else {
        handle_logout_browser(req, state, db)
    }
}

fn handle_logout_browser(req: &RawRequest, state: &AppState, db: &Db) -> Result<RawResponse, Busy> {
    // The user the browser's refresh token belonged to, read before the revoke
    // so the log can name them. An absent or expired token names no user. The
    // cookies are read from every header field, not only the first.
    let mut user_id = String::new();
    if let Some(token) = all_cookies(req)
        .as_deref()
        .and_then(|h| cookie(h, "refresh"))
        .map(|v| v.to_string())
    {
        let token_hash = hash_token(&token);
        match db.refresh_token_verify(&token_hash) {
            Ok(Some(id)) => user_id = id,
            Ok(None) => {}
            Err(e) if e.is_busy() => return Err(Busy { verified: None }),
            Err(_) => {}
        }
    }

    // A browser logout ends the whole session, not just the cookie it sent: a
    // copied refresh token must die with it. When the cookie named a user,
    // revoke every refresh token of that user and end every session token, the
    // way the API logout does.
    if !user_id.is_empty() {
        if let Err(e) = db.refresh_tokens_revoke_all(&user_id) {
            if e.is_busy() {
                return Err(Busy { verified: None });
            }
        }
        if let Err(e) = db.sessions_revoke_for_user(&user_id) {
            if e.is_busy() {
                return Err(Busy { verified: None });
            }
        }
    }
    info!(user_id = %user_id, "logout (browser)");

    let clear_session = "session=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0";
    // The same `Path={prefix}` the login sets, so the browser sends the
    // cookie to this route and the clear matches what it received.
    let clear_refresh = format!(
        "refresh=; HttpOnly; Secure; SameSite=Lax; Path={}; Max-Age=0",
        state.prefix
    );

    Ok(RawResponse::new(302)
        .header("Location", "/")
        .header("Set-Cookie", clear_session)
        .header("Set-Cookie", clear_refresh))
}

fn handle_logout_api(req: &RawRequest, state: &AppState, db: &Db) -> Result<RawResponse, Busy> {
    // Extract the user from a bearer token, check the token's row the way
    // `/check` does, then revoke every refresh token and end every session.
    if let Some(auth) = req.header("authorization") {
        let token = auth
            .trim_start_matches("Bearer ")
            .trim_start_matches("bearer ");
        let decode_result = state.keys.jwt.decode_access(token).ok();
        if let Some((kind, data)) = decode_result {
            // An API token must still name a live row, as `/check` requires. A
            // session token is accepted on its signature, the same as `/check`.
            if kind == TokenKind::Api {
                let token_hash = hash_token(token);
                match db.api_token_verify(&token_hash) {
                    Ok(Some(_)) => {}
                    Ok(None) => return Ok(unauthorised()),
                    Err(e) if e.is_busy() => return Err(Busy { verified: None }),
                    Err(_) => return Ok(internal_error()),
                }
            }
            let user_id = &data.claims.sub;
            if let Err(e) = db.refresh_tokens_revoke_all(user_id) {
                if e.is_busy() {
                    return Err(Busy { verified: None });
                }
            }
            if let Err(e) = db.sessions_revoke_for_user(user_id) {
                if e.is_busy() {
                    return Err(Busy { verified: None });
                }
            }
            info!(user_id = %user_id, "logout (api)");
        }
    }
    Ok(RawResponse::new(204))
}

// ─── GET /auth/public-key ─────────────────────────────────────────────────────

fn handle_public_key(state: &AppState) -> RawResponse {
    let pem = state.keys.public_key_pem.clone();
    RawResponse::new(200)
        .content_type("application/x-pem-file")
        .body(pem)
}

// ─── POST /check ─────────────────────────────────────────────────────────────

/// Answer the current identity for an access token.
///
/// The token proves which user is asking. The roles and groups come from the
/// database, so a role change is visible without a new token, which is the
/// reason this route exists. The answer is the decision for this request only:
/// it carries no cache hint, because nothing caches a decision, so a revocation
/// or a role change counts from the next request.
///
/// A locked database is 503 at once. The edge has its own 50 ms deadline and
/// will have given up long before this service's one-second deferral would
/// answer, so deferring here would only waste the connection. A 503 is also not
/// a 401: the credential may be valid, and the edge must not cache a refusal
/// the authority did not make.
fn handle_check(req: &RawRequest, state: &AppState, db: &Db) -> RawResponse {
    let Some(token) = bearer_token(req) else {
        return unauthorised();
    };
    // The edge names a route whose requirement is exactly `password-change`
    // with an `X-Require` header, and nowhere else. Only that route may be
    // reached by a session whose user must change their password first, and
    // only a session reaches it: an API token is not a session.
    let is_password_change = req
        .header("x-require")
        .is_some_and(|value| value.eq_ignore_ascii_case("password-change"));

    // Verifies the signature, the kind, the issuer, the audience and the
    // expiry. Only `sub` is read from the claims; the identity itself is the
    // database's.
    let (kind, data) = if is_password_change {
        let Ok(data) = state.keys.jwt.decode_session(token) else {
            return unauthorised();
        };
        (TokenKind::Access, data)
    } else {
        let Ok((kind, data)) = state.keys.jwt.decode_access(token) else {
            return unauthorised();
        };
        (kind, data)
    };
    // An API token is refused unless its hash still names a live row: a revoked
    // token has no row, so `token revoke` ends it at the next check. A session
    // token has no row and is checked by its signature alone.
    if kind == TokenKind::Api {
        let token_hash = hash_token(token);
        match db.api_token_verify(&token_hash) {
            Ok(Some(_)) => {}
            Ok(None) => return unauthorised(),
            Err(e) => return db_failure(e),
        }
    }
    let user = match db.user_get_by_id(&data.claims.sub) {
        Ok(Some(user)) => user,
        // A deleted user is a revoked user. An empty role list would describe
        // an identity the database no longer holds, so it is refused.
        Ok(None) => return unauthorised(),
        Err(e) => return db_failure(e),
    };
    // A session token minted before the user's revocation timestamp is ended:
    // logout, a password change and `sessions revoke-all` bump that timestamp,
    // which is what lets a stolen session cookie be stopped without rotating
    // the signing key. API tokens carry no session and keep their own row.
    if kind == TokenKind::Access {
        let valid_after = match db.user_sessions_valid_after(&user.id) {
            Ok(v) => v,
            Err(e) => return db_failure(e),
        };
        if data.claims.iat < valid_after {
            return unauthorised();
        }
    }
    // The gate the forced change relies on: a user whose flag is still set is
    // refused on every route but the change page, with a reason the edge can
    // tell apart from a wrong or missing credential.
    if user.must_change_password && !is_password_change {
        return password_change_required();
    }
    let groups = match db.user_groups(&user.username) {
        Ok(groups) => groups,
        Err(e) => return db_failure(e),
    };

    let body = serde_json::json!({
        "sub":      user.id,
        "username": user.username,
        "roles":    user.roles,
        "groups":   groups,
    });
    RawResponse::new(200)
        .header("Cache-Control", "no-store")
        .content_type("application/json")
        .body(body.to_string())
}

/// The distinguishable refusal for a valid session whose user must change
/// their password first: 403, not 401, and a body the edge reads.
fn password_change_required() -> RawResponse {
    RawResponse::new(403)
        .content_type("application/json")
        .body(r#"{"error":"password_change_required"}"#)
}

/// The bearer token from `Authorization`, or `None`.
fn bearer_token(req: &RawRequest) -> Option<&str> {
    let (scheme, token) = req.header("authorization")?.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token)
}

/// Map a database failure to an answer.
///
/// A lock is transient and the credential may be valid, so it is 503 and never
/// a 401: a 401 would refuse a credential this service did not judge.
fn db_failure(error: AuthError) -> RawResponse {
    if error.is_busy() {
        return unavailable();
    }
    warn!(error = %error, "db error on check");
    internal_error()
}

fn unauthorised() -> RawResponse {
    RawResponse::new(401)
        .content_type("application/json")
        .body(r#"{"error":"unauthorised"}"#)
}

/// The 403 a cross-site state-changing request is refused with. It must not
/// tell the caller which of the two checks fired.
fn forbidden() -> RawResponse {
    RawResponse::new(403)
        .content_type("application/json")
        .body(r#"{"error":"forbidden"}"#)
}

/// The joined `Cookie` header, so a session or refresh cookie carried in a
/// later header field is read the same way a first-field one is. HTTP/2 and
/// HTTP/3 clients may split cookies across fields.
fn all_cookies(req: &RawRequest) -> Option<String> {
    combined_cookie_header(&req.headers)
}

/// Whether a state-changing request must be refused as cross-site: a
/// `Sec-Fetch-Site: cross-site` value, or an `Origin` naming another host.
fn is_cross_site(req: &RawRequest) -> bool {
    is_cross_site_post(
        &req.method,
        req.header("sec-fetch-site"),
        req.header("origin"),
        req.header("host"),
    )
}

fn unavailable() -> RawResponse {
    RawResponse::new(503)
        .content_type("application/json")
        .body(r#"{"error":"unavailable"}"#)
}

// ─── POST /auth/password ─────────────────────────────────────────────────────

/// The change-password route: reads the current password, validates the new
/// one, sets it and issues a normal session and refresh token.
///
/// The credential is the `session` cookie or a bearer token, and it must be a
/// normal session token. A wrong current password is a login failure in every
/// respect: it counts toward both limits and a locked account is refused before
/// the verify.
fn handle_password(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    // A cross-site form post is refused, behind the SameSite cookie rule. An
    // older client that sends neither header is allowed.
    if is_cross_site(req) {
        return Ok(forbidden());
    }
    // The per-IP budget applies here exactly as it does to login: a blocked
    // address answers 429 before the password is checked.
    {
        let rl = state.rate_limiter.borrow();
        if rl.is_blocked(peer_ip) {
            warn!(ip = %peer_ip, "rate limit exceeded on password change");
            let retry_after = rl.retry_after_secs(peer_ip).max(1).to_string();
            return Ok(RawResponse::new(429)
                .header("Retry-After", retry_after)
                .body("Too Many Requests"));
        }
    }

    let fields = parse_form_body(&req.body);
    let current_password = form_field(&fields, "current_password").unwrap_or("");
    let new_password = form_field(&fields, "new_password").unwrap_or("");
    let new_password_confirm = form_field(&fields, "new_password_confirm").unwrap_or("");
    let next = validate_next(form_field(&fields, "next"));

    // The credential is the `session` cookie or a bearer token, and it must be
    // a normal session token that passes the same revocation gate `/check`
    // applies. The password route is the one place a user whose password must
    // change may still go, so the must-change gate is lifted here.
    let loaded = match session_user_checked(req, state, db, true)? {
        Some(user) => user,
        None => return Ok(redirect_to_login(state)),
    };

    // The account lock, checked before the verify exactly as login does, so
    // the lock state is never revealed.
    match account_lock_check(state, db, &loaded.username, current_password, peer_ip) {
        Ok(true) => return Ok(password_failure(state, "invalid_current", &next)),
        Ok(false) => {}
        Err(e) if e.is_busy() => return Err(Busy { verified: None }),
        Err(e) => {
            warn!(error = %e, "db error checking the account lock");
            return Ok(internal_error());
        }
    }

    let user = match db.user_verify_password(&loaded.username, current_password) {
        Ok(Some(user)) => user,
        Ok(None) => {
            // The user was loaded from the token's subject above, so the
            // account exists and only the password was wrong.
            warn!(
                ip = %peer_ip,
                username = clean_log_field(&loaded.username, LOG_USERNAME_MAX_CHARS),
                known_user = true,
                reason = "invalid_current",
                "password change failure"
            );
            match record_password_failure(state, db, &loaded.username, peer_ip) {
                Ok(()) => {}
                Err(e) if e.is_busy() => return Err(Busy { verified: None }),
                Err(e) => {
                    warn!(error = %e, "db error recording the password-change failure");
                    return Ok(internal_error());
                }
            }
            return Ok(password_failure(state, "invalid_current", &next));
        }
        Err(e) if e.is_busy() => return Err(Busy { verified: None }),
        Err(e) => {
            warn!(error = %e, "db error verifying the current password");
            return Ok(internal_error());
        }
    };

    // The new password: length first, then the two equality checks. NIST
    // 800-63B sets no rule beyond the length, so nothing else is checked.
    if new_password.chars().count() < state.min_password_length as usize {
        return Ok(password_failure(state, "too_short", &next));
    }
    if !m6_core::constant_time::eq_str(new_password, new_password_confirm) {
        return Ok(password_failure(state, "mismatch", &next));
    }
    if m6_core::constant_time::eq_str(new_password, current_password) {
        return Ok(password_failure(state, "same_as_current", &next));
    }

    match finish_password_change(state, db, &user, new_password, peer_ip) {
        Ok((access_jwt, refresh_jwt)) => {
            let session_cookie = format!(
                "session={}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={}",
                access_jwt, state.access_ttl
            );
            let refresh_cookie = format!(
                "refresh={}; HttpOnly; Secure; SameSite=Lax; Path={}; Max-Age={}",
                refresh_jwt, state.prefix, state.refresh_ttl
            );
            Ok(RawResponse::new(302)
                .header("Location", url_encode_path(&next))
                .header("Set-Cookie", session_cookie)
                .header("Set-Cookie", refresh_cookie))
        }
        Err(LoginFailure::Busy) => Err(Busy { verified: None }),
        Err(LoginFailure::Response(resp)) => Ok(resp),
    }
}

/// A 302 to the login page, for a missing or wrong credential.
fn redirect_to_login(state: &AppState) -> RawResponse {
    RawResponse::new(302).header("Location", state.login_page.as_str())
}

/// A 302 back to the change page with a stable error code and the original
/// `next`.
fn password_failure(state: &AppState, code: &str, next: &str) -> RawResponse {
    RawResponse::new(302).header(
        "Location",
        format!(
            "{}?error={}&next={}",
            state.change_password_page,
            code,
            url_encode_path(next)
        ),
    )
}

// ─── Passkeys ────────────────────────────────────────────────────────────────

/// The base64url string form of a credential id, the `passkeys` row key.
fn cred_id_string(cred_id: &m6_auth::webauthn::CredentialID) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(cred_id.as_ref())
}

/// 404 when the config names no `[passkey]` section.
fn passkeys_not_configured() -> RawResponse {
    RawResponse::new(404)
        .content_type("application/json")
        .body(r#"{"error":"not_configured"}"#)
}

/// A 400 for a body that does not parse.
fn bad_request() -> RawResponse {
    RawResponse::new(400)
        .content_type("application/json")
        .body(r#"{"error":"bad_request"}"#)
}

/// A 400 for an unknown, expired or replayed challenge id.
fn invalid_challenge() -> RawResponse {
    RawResponse::new(400)
        .content_type("application/json")
        .body(r#"{"error":"invalid_challenge"}"#)
}

/// A 400 for a registration the authenticator refused or the server could not
/// verify.
fn registration_failed() -> RawResponse {
    RawResponse::new(400)
        .content_type("application/json")
        .body(r#"{"error":"registration_failed"}"#)
}

/// A 400 for a credential id that is already registered, which the WebAuthn
/// specification requires the server to refuse.
fn duplicate_credential() -> RawResponse {
    RawResponse::new(400)
        .content_type("application/json")
        .body(r#"{"error":"duplicate_credential"}"#)
}

/// A 401 for an assertion the server could not verify.
fn authentication_failed() -> RawResponse {
    RawResponse::new(401)
        .content_type("application/json")
        .body(r#"{"error":"authentication_failed"}"#)
}

/// The 401 a failed second factor answers. One body for every failure, so a
/// wrong password, a locked account and a failed assertion are
/// indistinguishable to the caller.
fn second_factor_failed() -> RawResponse {
    RawResponse::new(401)
        .content_type("application/json")
        .body(r#"{"error":"invalid_second_factor"}"#)
}

/// The outcome of verifying a finished assertion and advancing the credential's
/// stored counter. The sign-in path and the passkey second factor share this so
/// the two cannot drift apart.
enum AssertionOutcome {
    /// The assertion verified: the credential's user id and the `next` target
    /// the consumed challenge carried.
    Verified { user_id: String, next: String },
    /// The challenge id is unknown, expired or already used.
    InvalidChallenge,
    /// The assertion did not verify.
    Failed,
    /// The database or a stored credential was not usable. The challenge is
    /// already consumed, so a retry could not run the ceremony again.
    Unavailable,
}

/// Verify a finished assertion against its single-use challenge and advance the
/// stored counter of the credential that produced it, when the assertion moved
/// it.
///
/// `expected_user` is `None` for the sign-in path, which authenticates whoever
/// the challenge names, and `Some(id)` for a second factor, which must be the
/// session's own account.
fn verify_assertion(
    state: &AppState,
    db: &Db,
    challenge_id: &str,
    credential: &PublicKeyCredential,
    expected_user: Option<&str>,
    peer_ip: &str,
) -> AssertionOutcome {
    let (auth_state, user_id, next) = match state.challenges.borrow_mut().take(challenge_id) {
        Some(ChallengeState::Authenticate {
            state,
            user_id,
            next,
        }) => (state, user_id, next),
        _ => return AssertionOutcome::InvalidChallenge,
    };
    if let Some(expected) = expected_user {
        if user_id != expected {
            // A challenge minted for another account proves nothing about this
            // one. The challenge is consumed, so the failure is final.
            return AssertionOutcome::Failed;
        }
    }
    let webauthn = match &state.webauthn {
        Some(webauthn) => webauthn,
        None => return AssertionOutcome::InvalidChallenge,
    };
    let result = match webauthn.finish_authentication(credential, &auth_state) {
        Ok(result) => result,
        Err(e) => {
            warn!(error = %e, "passkey authentication failed");
            note_login_failure(state, peer_ip);
            return AssertionOutcome::Failed;
        }
    };

    // Advance the stored counter and backup state of the credential that was
    // used, when the assertion moved them.
    let cred_id = cred_id_string(result.cred_id());
    let records = match db.passkey_list(&user_id) {
        Ok(records) => records,
        Err(e) => {
            warn!(error = %e, "db error listing passkeys");
            return AssertionOutcome::Unavailable;
        }
    };
    let Some(record) = records.iter().find(|r| r.cred_id == cred_id) else {
        warn!(cred_id = %cred_id, "the authenticated credential is not stored");
        return AssertionOutcome::Unavailable;
    };
    let mut passkey: Passkey = match serde_json::from_str(&record.credential) {
        Ok(passkey) => passkey,
        Err(e) => {
            warn!(error = %e, cred_id = %cred_id, "a stored passkey is not valid");
            return AssertionOutcome::Unavailable;
        }
    };
    if passkey.update_credential(&result) == Some(true) {
        let credential = serde_json::to_string(&passkey).expect("a Passkey serialises");
        if let Err(e) = db.passkey_update_credential(&cred_id, &credential) {
            warn!(error = %e, "db error advancing the credential counter");
            return AssertionOutcome::Unavailable;
        }
    }
    AssertionOutcome::Verified { user_id, next }
}

/// Verify the current password of an account that stores one, the second factor
/// a session-authorized passkey write demands. Mirrors the password-change
/// route's check: the account lock is consulted before the verify, a wrong
/// password counts toward both limits (the growing per-account delay included),
/// and a correct password clears both. Returns the response to send on failure,
/// `None` on success.
fn verify_current_password(
    state: &AppState,
    db: &Db,
    user: &m6_auth::User,
    current_password: &str,
    peer_ip: &str,
) -> Result<Option<RawResponse>, Busy> {
    match account_lock_check(state, db, &user.username, current_password, peer_ip) {
        Ok(true) => return Ok(Some(second_factor_failed())),
        Ok(false) => {}
        Err(e) if e.is_busy() => return Err(Busy { verified: None }),
        Err(e) => {
            warn!(error = %e, "db error checking the account lock");
            return Ok(Some(internal_error()));
        }
    }
    match db.user_verify_password(&user.username, current_password) {
        Ok(Some(_)) => {}
        Ok(None) => {
            // The account was already loaded, so only the password was wrong.
            warn!(
                ip = %peer_ip,
                username = clean_log_field(&user.username, LOG_USERNAME_MAX_CHARS),
                known_user = true,
                reason = "invalid_current",
                "passkey write failure"
            );
            match record_password_failure(state, db, &user.username, peer_ip) {
                Ok(()) => {}
                Err(e) if e.is_busy() => return Err(Busy { verified: None }),
                Err(e) => {
                    warn!(error = %e, "db error recording the passkey write failure");
                    return Ok(Some(internal_error()));
                }
            }
            return Ok(Some(second_factor_failed()));
        }
        Err(e) if e.is_busy() => return Err(Busy { verified: None }),
        Err(e) => {
            warn!(error = %e, "db error verifying the current password");
            return Ok(Some(internal_error()));
        }
    }
    match note_password_success(state, db, &user.username, peer_ip) {
        Ok(()) => Ok(None),
        Err(LoginFailure::Busy) => Err(Busy { verified: None }),
        Err(LoginFailure::Response(resp)) => Ok(Some(resp)),
    }
}

/// Verify an assertion from an already-registered passkey, the second factor an
/// account with no password presents. The assertion rides the same authenticate
/// ceremony as a sign-in: the request carries the challenge id from
/// `authenticate/begin` and the finished credential.
fn verify_passkey_second_factor(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    user: &m6_auth::User,
    peer_ip: &str,
) -> Option<RawResponse> {
    #[derive(serde::Deserialize)]
    struct SecondFactorAssertion {
        #[serde(default)]
        challenge_id: String,
        #[serde(default)]
        credential: Option<PublicKeyCredential>,
    }
    let body: SecondFactorAssertion = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => return Some(second_factor_failed()),
    };
    let Some(credential) = body.credential else {
        return Some(second_factor_failed());
    };
    match verify_assertion(
        state,
        db,
        &body.challenge_id,
        &credential,
        Some(&user.id),
        peer_ip,
    ) {
        AssertionOutcome::Verified { .. } => None,
        AssertionOutcome::Unavailable => Some(unavailable()),
        _ => Some(second_factor_failed()),
    }
}

/// Verify the second factor a session-authorized passkey write demands: the
/// account's current password, or, for an account that stores no password, an
/// assertion from one of its already-registered passkeys. Returns the response
/// to send on failure, `None` on success. The account is already loaded, so a
/// failure reveals only that the second factor did not pass, never which check
/// failed.
fn verify_second_factor(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    user: &m6_auth::User,
    current_password: &str,
    peer_ip: &str,
) -> Result<Option<RawResponse>, Busy> {
    match db.user_has_password(&user.username) {
        Ok(true) => verify_current_password(state, db, user, current_password, peer_ip),
        Ok(false) => Ok(verify_passkey_second_factor(req, state, db, user, peer_ip)),
        Err(e) if e.is_busy() => Err(Busy { verified: None }),
        Err(e) => {
            warn!(error = %e, "db error checking whether the account has a password");
            Ok(Some(internal_error()))
        }
    }
}

/// A session token that passes the same gates `/check` applies, on the routes
/// that carry a session directly to the auth server: the signature and kind,
/// the `sessions_valid_after` revocation and the must-change-password flag.
///
/// `allow_password_change` is true only on the password route, which a user
/// whose password must change has to reach; every other route refuses such a
/// session, exactly as `/check` refuses it.
fn session_user_checked(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    allow_password_change: bool,
) -> Result<Option<m6_auth::User>, Busy> {
    let token = all_cookies(req)
        .as_deref()
        .and_then(|h| cookie(h, "session"))
        .map(|v| v.to_string())
        .or_else(|| bearer_token(req).map(|v| v.to_string()));
    let Some(token) = token else {
        return Ok(None);
    };
    let (kind, data) = match state.keys.jwt.decode_access(&token) {
        Ok(decoded) => decoded,
        Err(_) => return Ok(None),
    };
    if kind != TokenKind::Access {
        return Ok(None);
    }
    let user = match db.user_get_by_id(&data.claims.sub) {
        Ok(Some(user)) => user,
        Ok(None) => return Ok(None),
        Err(e) if e.is_busy() => return Err(Busy { verified: None }),
        Err(e) => {
            warn!(error = %e, "db error loading the session user");
            return Ok(None);
        }
    };
    // A session token minted before the user's revocation timestamp is ended:
    // logout, a password change and `sessions revoke-all` bump that timestamp.
    let valid_after = match db.user_sessions_valid_after(&user.id) {
        Ok(v) => v,
        Err(e) if e.is_busy() => return Err(Busy { verified: None }),
        Err(e) => {
            warn!(error = %e, "db error reading the session's revocation");
            return Ok(None);
        }
    };
    if data.claims.iat < valid_after {
        return Ok(None);
    }
    // The forced change gate: a user whose flag is still set is refused on
    // every route but the password route.
    if user.must_change_password && !allow_password_change {
        return Ok(None);
    }
    Ok(Some(user))
}

/// The signed-in user from the session cookie or a bearer session token, or
/// `None` when there is no valid session. An API token is not a session, so it
/// cannot manage passkeys, and a session the revocation or must-change gate
/// has ended is `None` too.
fn session_user(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
) -> Result<Option<m6_auth::User>, Busy> {
    session_user_checked(req, state, db, false)
}

/// The `name` and `current_password` fields of a session-authorized register
/// begin request, read from a form or a JSON body. A missing or malformed
/// field is empty.
fn parse_register_begin(req: &RawRequest) -> (String, String) {
    let ct = req.content_type().unwrap_or("").to_ascii_lowercase();
    if ct.contains("application/json") {
        #[derive(serde::Deserialize)]
        struct Body {
            #[serde(default)]
            name: String,
            #[serde(default)]
            current_password: String,
        }
        match serde_json::from_slice::<Body>(&req.body) {
            Ok(b) => (b.name, b.current_password),
            Err(_) => (String::new(), String::new()),
        }
    } else {
        let fields = parse_form_body(&req.body);
        (
            form_field(&fields, "name").unwrap_or("").to_string(),
            form_field(&fields, "current_password")
                .unwrap_or("")
                .to_string(),
        )
    }
}

/// The `enrolment_code` and `name` fields of an enrolment begin request, read
/// from a form or a JSON body. A missing or malformed field is empty.
fn parse_enrol_begin(req: &RawRequest) -> (String, String) {
    let ct = req.content_type().unwrap_or("").to_ascii_lowercase();
    if ct.contains("application/json") {
        #[derive(serde::Deserialize)]
        struct Body {
            #[serde(default)]
            enrolment_code: String,
            #[serde(default)]
            name: String,
        }
        match serde_json::from_slice::<Body>(&req.body) {
            Ok(b) => (b.enrolment_code, b.name),
            Err(_) => (String::new(), String::new()),
        }
    } else {
        let fields = parse_form_body(&req.body);
        (
            form_field(&fields, "enrolment_code")
                .unwrap_or("")
                .to_string(),
            form_field(&fields, "name").unwrap_or("").to_string(),
        )
    }
}

/// The `username` and `next` fields of an authenticate begin request.
fn parse_auth_begin(req: &RawRequest) -> (String, String) {
    let ct = req.content_type().unwrap_or("").to_ascii_lowercase();
    if ct.contains("application/json") {
        #[derive(serde::Deserialize)]
        struct Body {
            #[serde(default)]
            username: String,
            #[serde(default)]
            next: String,
        }
        match serde_json::from_slice::<Body>(&req.body) {
            Ok(b) => (b.username, b.next),
            Err(_) => (String::new(), String::new()),
        }
    } else {
        let fields = parse_form_body(&req.body);
        (
            form_field(&fields, "username").unwrap_or("").to_string(),
            form_field(&fields, "next").unwrap_or("").to_string(),
        )
    }
}

/// Start the registration ceremony for an account whose authorisation already
/// passed, and answer with the creation options. The session and the enrolment
/// begin routes share this, so the two cannot drift apart on the ceremony.
fn start_registration(
    state: &AppState,
    webauthn: &WebauthnEngine,
    user: &m6_auth::User,
    name: String,
) -> Result<RawResponse, Busy> {
    let (ccr, reg_state) =
        match webauthn.begin_registration(&user.id, &user.username, &user.username, None) {
            Ok(pair) => pair,
            Err(e) => {
                warn!(error = %e, "failed to begin a registration");
                return Ok(internal_error());
            }
        };

    let challenge_id = match state
        .challenges
        .borrow_mut()
        .insert(ChallengeState::Register {
            state: reg_state,
            user_id: user.id.clone(),
            name,
        }) {
        Some(id) => id,
        None => {
            warn!("passkey challenge store full");
            return Ok(unavailable());
        }
    };

    let body = serde_json::json!({ "challenge_id": challenge_id, "options": ccr });
    Ok(RawResponse::new(200)
        .header("Cache-Control", "no-store")
        .content_type("application/json")
        .body(body.to_string()))
}

/// POST {prefix}/passkey/register/begin: start a registration authorised by a
/// signed-in session. The session alone is not enough, so the account's second
/// factor must also pass before the ceremony starts, and the site routes this
/// behind whatever guard it wants (for example `require = "role:admin"`).
fn handle_passkey_register_begin(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    if is_cross_site(req) {
        return Ok(forbidden());
    }
    let is_json = req
        .content_type()
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("application/json");
    {
        let rl = state.rate_limiter.borrow();
        if rl.is_blocked(peer_ip) {
            warn!(ip = %peer_ip, "rate limit exceeded on passkey registration");
            let retry_after = rl.retry_after_secs(peer_ip).max(1).to_string();
            return Ok(rate_limited_response(is_json, &retry_after));
        }
    }
    let Some(webauthn) = &state.webauthn else {
        return Ok(passkeys_not_configured());
    };

    // Every begin counts against the per-address budget, the same as the
    // authenticate begin, so a caller that starts many ceremonies meets the
    // throttle. A successful finish clears it.
    note_login_failure(state, peer_ip);

    let (name, current_password) = parse_register_begin(req);
    let name = if name.is_empty() {
        "passkey".to_string()
    } else {
        name
    };

    let user = match session_user(req, state, db)? {
        Some(user) => user,
        None => return Ok(unauthorised()),
    };

    // A session-authorized registration is a sensitive write: the session
    // alone is not enough, and the second factor must pass before the ceremony
    // starts.
    if let Some(resp) = verify_second_factor(req, state, db, &user, &current_password, peer_ip)? {
        return Ok(resp);
    }

    start_registration(state, webauthn, &user, name)
}

/// POST {prefix}/passkey/enrol/begin: start a registration authorised by a
/// single-use enrolment code, with no session and no second factor. This is the
/// route a deployment exposes publicly (rate-limited) so a code from
/// `m6-auth-cli user passkey-enrol` can boot an account's first passkey.
fn handle_passkey_enrol_begin(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    if is_cross_site(req) {
        return Ok(forbidden());
    }
    let is_json = req
        .content_type()
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("application/json");
    {
        let rl = state.rate_limiter.borrow();
        if rl.is_blocked(peer_ip) {
            warn!(ip = %peer_ip, "rate limit exceeded on passkey enrolment");
            let retry_after = rl.retry_after_secs(peer_ip).max(1).to_string();
            return Ok(rate_limited_response(is_json, &retry_after));
        }
    }
    let Some(webauthn) = &state.webauthn else {
        return Ok(passkeys_not_configured());
    };

    // Every begin counts against the per-address budget, the same as the
    // session register begin, so a caller that tries codes meets the throttle.
    note_login_failure(state, peer_ip);

    let (code, name) = parse_enrol_begin(req);
    let name = if name.is_empty() {
        "passkey".to_string()
    } else {
        name
    };

    let code_hash = hash_token(&code);
    let user_id = match db.enrolment_code_redeem(&code_hash) {
        Ok(Some(id)) => id,
        Ok(None) => {
            return Ok(RawResponse::new(401)
                .content_type("application/json")
                .body(r#"{"error":"invalid_enrolment_code"}"#));
        }
        Err(e) if e.is_busy() => return Err(Busy { verified: None }),
        Err(e) => {
            warn!(error = %e, "db error redeeming an enrolment code");
            return Ok(internal_error());
        }
    };
    let user = match db.user_get_by_id(&user_id) {
        Ok(Some(user)) => user,
        Ok(None) => return Ok(unauthorised()),
        Err(e) if e.is_busy() => return Err(Busy { verified: None }),
        Err(e) => {
            warn!(error = %e, "db error loading the enrolled user");
            return Ok(internal_error());
        }
    };

    start_registration(state, webauthn, &user, name)
}

/// POST {prefix}/passkey/register/finish: verify the authenticator's reply and
/// store the credential.
fn handle_passkey_register_finish(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    if is_cross_site(req) {
        return Ok(forbidden());
    }
    {
        let rl = state.rate_limiter.borrow();
        if rl.is_blocked(peer_ip) {
            warn!(ip = %peer_ip, "rate limit exceeded on passkey registration");
            let retry_after = rl.retry_after_secs(peer_ip).max(1).to_string();
            return Ok(rate_limited_response(true, &retry_after));
        }
    }
    let Some(webauthn) = &state.webauthn else {
        return Ok(passkeys_not_configured());
    };

    #[derive(serde::Deserialize)]
    struct FinishRegister {
        challenge_id: String,
        credential: RegisterPublicKeyCredential,
    }
    let body: FinishRegister = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => return Ok(bad_request()),
    };

    let (reg_state, user_id, name) = match state.challenges.borrow_mut().take(&body.challenge_id) {
        Some(ChallengeState::Register {
            state,
            user_id,
            name,
        }) => (state, user_id, name),
        _ => return Ok(invalid_challenge()),
    };

    let passkey = match webauthn.finish_registration(&body.credential, &reg_state) {
        Ok(passkey) => passkey,
        Err(e) => {
            warn!(error = %e, "registration failed");
            return Ok(registration_failed());
        }
    };
    let cred_id = cred_id_string(passkey.cred_id());

    match db.passkey_cred_id_exists(&cred_id) {
        Ok(false) => {}
        Ok(true) => return Ok(duplicate_credential()),
        Err(e) => {
            warn!(error = %e, "db error checking the credential id");
            return Ok(unavailable());
        }
    }

    let credential = serde_json::to_string(&passkey).expect("a Passkey serialises");
    match db.passkey_store(&cred_id, &user_id, &name, &credential) {
        Ok(()) => {}
        Err(e) => {
            warn!(error = %e, "db error storing the passkey");
            return Ok(unavailable());
        }
    }

    info!(cred_id = %cred_id, "passkey registered");
    // The begin counted against the per-address budget; a successful finish
    // clears it, the same way a successful login clears a failed attempt.
    note_login_success(state, peer_ip);
    let body = serde_json::json!({ "id": cred_id, "name": name });
    Ok(RawResponse::new(200)
        .header("Cache-Control", "no-store")
        .content_type("application/json")
        .body(body.to_string()))
}

/// The answer an authenticate begin gives for a username with no usable
/// passkey (absent, or a real account with none): 200 with a real-looking
/// ceremony whose challenge id names no stored state, so the finish refuses it
/// as an unknown challenge. The response shape and the work are the same as a
/// real user's, so the answer does not reveal whether the username exists.
/// `known_user` changes only the log line, never the answer.
fn placeholder_authentication(
    webauthn: &WebauthnEngine,
    peer_ip: &str,
    known_user: bool,
) -> RawResponse {
    let (rcr, _state) = match webauthn.begin_authentication(&[]) {
        Ok(pair) => pair,
        Err(e) => {
            warn!(error = %e, "failed to build a placeholder authentication");
            return internal_error();
        }
    };
    warn!(
        ip = %peer_ip,
        known_user = known_user,
        reason = "invalid_credentials",
        "passkey sign-in failure"
    );
    let body = serde_json::json!({ "challenge_id": m6_core::random::random_hex_token::<32>(), "options": rcr });
    RawResponse::new(200)
        .header("Cache-Control", "no-store")
        .content_type("application/json")
        .body(body.to_string())
}

/// POST {prefix}/passkey/authenticate/begin: start a sign-in for a username.
fn handle_passkey_authenticate_begin(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    if is_cross_site(req) {
        return Ok(forbidden());
    }
    let is_json = req
        .content_type()
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("application/json");
    {
        let rl = state.rate_limiter.borrow();
        if rl.is_blocked(peer_ip) {
            warn!(ip = %peer_ip, "rate limit exceeded on passkey sign-in");
            let retry_after = rl.retry_after_secs(peer_ip).max(1).to_string();
            return Ok(rate_limited_response(is_json, &retry_after));
        }
    }
    let Some(webauthn) = &state.webauthn else {
        return Ok(passkeys_not_configured());
    };

    let (username, next) = parse_auth_begin(req);
    let username = username.trim();
    if username.is_empty() {
        return Ok(bad_request());
    }
    let next = validate_next(Some(&next));

    // Every begin counts against the per-address budget, so a caller that
    // starts many ceremonies meets the throttle the way repeated failed
    // passwords do, and cannot fill the challenge store.
    note_login_failure(state, peer_ip);

    let user = match db.user_get(username) {
        Ok(Some(user)) => user,
        Ok(None) => {
            // A missing user answers exactly like a real one: 200 with a
            // ceremony that cannot finish, so the response does not say the
            // username is absent. The username is not logged, the same rule
            // the password login follows.
            return Ok(placeholder_authentication(webauthn, peer_ip, false));
        }
        Err(e) if e.is_busy() => return Err(Busy { verified: None }),
        Err(e) => {
            warn!(error = %e, "db error loading the user");
            return Ok(internal_error());
        }
    };

    let records = match db.passkey_list(&user.id) {
        Ok(records) => records,
        Err(e) if e.is_busy() => return Err(Busy { verified: None }),
        Err(e) => {
            warn!(error = %e, "db error listing passkeys");
            return Ok(internal_error());
        }
    };
    let mut passkeys = Vec::with_capacity(records.len());
    for record in &records {
        match serde_json::from_str::<Passkey>(&record.credential) {
            Ok(passkey) => passkeys.push(passkey),
            Err(e) => {
                warn!(error = %e, cred_id = %record.cred_id, "a stored passkey is not valid");
                return Ok(internal_error());
            }
        }
    }
    if passkeys.is_empty() {
        // A real account with no passkey is indistinguishable from an absent
        // one: the same ceremony that cannot finish.
        return Ok(placeholder_authentication(webauthn, peer_ip, true));
    }
    let (rcr, auth_state) = match webauthn.begin_authentication(&passkeys) {
        Ok(pair) => pair,
        Err(e) => {
            warn!(error = %e, "failed to begin an authentication");
            return Ok(internal_error());
        }
    };

    let challenge_id = match state
        .challenges
        .borrow_mut()
        .insert(ChallengeState::Authenticate {
            state: auth_state,
            user_id: user.id,
            next,
        }) {
        Some(id) => id,
        None => {
            warn!("passkey challenge store full");
            return Ok(unavailable());
        }
    };

    let body = serde_json::json!({ "challenge_id": challenge_id, "options": rcr });
    Ok(RawResponse::new(200)
        .header("Cache-Control", "no-store")
        .content_type("application/json")
        .body(body.to_string()))
}

/// POST {prefix}/passkey/authenticate/finish: verify the assertion, advance the
/// stored counter and issue the same session and refresh a password login does.
fn handle_passkey_authenticate_finish(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    if is_cross_site(req) {
        return Ok(forbidden());
    }
    {
        let rl = state.rate_limiter.borrow();
        if rl.is_blocked(peer_ip) {
            warn!(ip = %peer_ip, "rate limit exceeded on passkey sign-in");
            let retry_after = rl.retry_after_secs(peer_ip).max(1).to_string();
            return Ok(rate_limited_response(true, &retry_after));
        }
    }
    if state.webauthn.is_none() {
        return Ok(passkeys_not_configured());
    }

    #[derive(serde::Deserialize)]
    struct FinishAuth {
        challenge_id: String,
        credential: PublicKeyCredential,
    }
    let body: FinishAuth = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => return Ok(bad_request()),
    };

    let (user_id, next) = match verify_assertion(
        state,
        db,
        &body.challenge_id,
        &body.credential,
        None,
        peer_ip,
    ) {
        AssertionOutcome::Verified { user_id, next } => (user_id, next),
        AssertionOutcome::InvalidChallenge => return Ok(invalid_challenge()),
        AssertionOutcome::Failed => return Ok(authentication_failed()),
        AssertionOutcome::Unavailable => return Ok(unavailable()),
    };

    let user = match db.user_get_by_id(&user_id) {
        Ok(Some(user)) => user,
        Ok(None) => return Ok(unauthorised()),
        Err(e) => {
            warn!(error = %e, "db error loading the user");
            return Ok(unavailable());
        }
    };

    // The same finish as a password login: clear the failure counts, issue both
    // tokens, store the refresh hash and log the success. A database lock here
    // is answered 503, because the challenge is already consumed and a retry
    // could not run the ceremony again.
    let (access_jwt, refresh_jwt) = match finish_login(state, db, &user, peer_ip) {
        Ok(pair) => pair,
        Err(LoginFailure::Busy) => return Ok(unavailable()),
        Err(LoginFailure::Response(resp)) => return Ok(resp),
    };

    // The browser's page script must never read a token, so the token pair
    // travels only in the HttpOnly cookies and the body carries `next` alone.
    // A browser is told apart from an API client by its cookies or its
    // `Sec-Fetch-Site` header, which only a browser sends; a caller with
    // neither receives the tokens in the body instead, the shape the JSON
    // login already follows.
    let browser = all_cookies(req).is_some() || req.header("sec-fetch-site").is_some();
    let mut answer = RawResponse::new(200)
        .header("Cache-Control", "no-store")
        .content_type("application/json");
    if browser {
        let session_cookie = format!(
            "session={}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={}",
            access_jwt, state.access_ttl
        );
        let refresh_cookie = format!(
            "refresh={}; HttpOnly; Secure; SameSite=Lax; Path={}; Max-Age={}",
            refresh_jwt, state.prefix, state.refresh_ttl
        );
        answer = answer
            .header("Set-Cookie", session_cookie)
            .header("Set-Cookie", refresh_cookie);
        Ok(answer.body(serde_json::json!({ "next": next }).to_string()))
    } else {
        Ok(answer.body(
            serde_json::json!({
                "access_token": access_jwt,
                "refresh_token": refresh_jwt,
                "expires_in": state.access_ttl,
                "next": next,
            })
            .to_string(),
        ))
    }
}

/// GET {prefix}/passkeys: list the signed-in user's passkeys.
fn handle_passkeys_list(req: &RawRequest, state: &AppState, db: &Db) -> RawResponse {
    if state.webauthn.is_none() {
        return passkeys_not_configured();
    }
    let user = match session_user(req, state, db) {
        Ok(Some(user)) => user,
        Ok(None) => return unauthorised(),
        Err(_) => return unavailable(),
    };
    let records = match db.passkey_list(&user.id) {
        Ok(records) => records,
        Err(e) => {
            warn!(error = %e, "db error listing passkeys");
            return unavailable();
        }
    };
    let passkeys: Vec<serde_json::Value> = records
        .into_iter()
        .map(|r| serde_json::json!({ "id": r.cred_id, "name": r.name, "created_at": r.created_at }))
        .collect();
    let body = serde_json::json!({ "passkeys": passkeys });
    RawResponse::new(200)
        .header("Cache-Control", "no-store")
        .content_type("application/json")
        .body(body.to_string())
}

/// POST {prefix}/passkeys/delete: remove one of the signed-in user's passkeys.
/// The signed-in session alone is not enough: the account's second factor must
/// pass first, so a stolen session cookie cannot remove a passkey.
fn handle_passkeys_delete(
    req: &RawRequest,
    state: &AppState,
    db: &Db,
    peer_ip: &str,
) -> Result<RawResponse, Busy> {
    if is_cross_site(req) {
        return Ok(forbidden());
    }
    {
        let rl = state.rate_limiter.borrow();
        if rl.is_blocked(peer_ip) {
            warn!(ip = %peer_ip, "rate limit exceeded on passkey delete");
            let retry_after = rl.retry_after_secs(peer_ip).max(1).to_string();
            return Ok(rate_limited_response(true, &retry_after));
        }
    }
    if state.webauthn.is_none() {
        return Ok(passkeys_not_configured());
    }
    let user = match session_user(req, state, db)? {
        Some(user) => user,
        None => return Ok(unauthorised()),
    };

    #[derive(serde::Deserialize)]
    struct DeleteBody {
        id: String,
        #[serde(default)]
        current_password: String,
    }
    let body: DeleteBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(_) => return Ok(bad_request()),
    };

    if let Some(resp) =
        verify_second_factor(req, state, db, &user, &body.current_password, peer_ip)?
    {
        return Ok(resp);
    }

    // Only a passkey the caller's own account holds is deleted.
    let records = match db.passkey_list(&user.id) {
        Ok(records) => records,
        Err(e) if e.is_busy() => return Err(Busy { verified: None }),
        Err(e) => {
            warn!(error = %e, "db error listing passkeys");
            return Ok(unavailable());
        }
    };
    if !records.iter().any(|r| r.cred_id == body.id) {
        return Ok(unauthorised());
    }
    match db.passkey_delete(&body.id) {
        Ok(_) => {}
        Err(e) if e.is_busy() => return Err(Busy { verified: None }),
        Err(e) => {
            warn!(error = %e, "db error deleting the passkey");
            return Ok(unavailable());
        }
    }
    info!(cred_id = %body.id, "passkey removed");
    Ok(RawResponse::new(200)
        .header("Cache-Control", "no-store")
        .content_type("application/json")
        .body(r#"{"deleted":true}"#))
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

/// Why a login whose password was right has not answered.
enum LoginFailure {
    /// The refresh-token write met a locked database: the loop tries again.
    Busy,
    /// The answer to send.
    Response(RawResponse),
}

/// Complete a login whose password was right: clear the IP's failure count,
/// issue both tokens, store the refresh hash, and log the success. The form and
/// JSON handlers share this sequence so the two cannot drift apart.
fn finish_login(
    state: &AppState,
    db: &Db,
    user: &m6_auth::User,
    peer_ip: &str,
) -> Result<(String, String), LoginFailure> {
    note_password_success(state, db, &user.username, peer_ip)?;

    let (access_jwt, refresh_jwt) =
        issue_tokens(state, &user.id, &user.username, &user.groups, &user.roles).map_err(|e| {
            warn!(error = %e, "failed to issue tokens");
            LoginFailure::Response(internal_error())
        })?;

    let refresh_hash = hash_token(&refresh_jwt);
    let now = now_secs();
    if let Err(e) = db.refresh_token_store(&user.id, &refresh_hash, now + state.refresh_ttl as i64)
    {
        // The login keeps the user it verified, so the retry skips bcrypt.
        if e.is_busy() {
            return Err(LoginFailure::Busy);
        }
        warn!(error = %e, "failed to store refresh token");
        return Err(LoginFailure::Response(internal_error()));
    }

    info!(username = %user.username, ip = %peer_ip, "login success");
    Ok((access_jwt, refresh_jwt))
}

/// Complete a password change whose current password was right: revoke every
/// old refresh token and every earlier session token, issue the new session
/// and refresh tokens, then set the new password.
///
/// The revokes come before the mint, so the new token's `iat` is never older
/// than the user's `sessions_valid_after` and the new session is not refused
/// at the next `/check`. The password write is last, after the refresh-token
/// store. A lock on the store or the revoke is safe to retry: the password is
/// still the old one, so the retry's current-password check passes and it
/// starts over. A lock on the password write itself also leaves the old
/// password in place, and the retry's revoke removes the refresh row the first
/// attempt stored, so nothing is orphaned.
fn finish_password_change(
    state: &AppState,
    db: &Db,
    user: &m6_auth::User,
    new_password: &str,
    peer_ip: &str,
) -> Result<(String, String), LoginFailure> {
    note_password_success(state, db, &user.username, peer_ip)?;

    if let Err(e) = db.refresh_tokens_revoke_all(&user.id) {
        if e.is_busy() {
            return Err(LoginFailure::Busy);
        }
        warn!(error = %e, "failed to revoke refresh tokens");
        return Err(LoginFailure::Response(internal_error()));
    }

    // A password change ends every session token minted so far, so a stolen
    // session cookie does not survive the owner changing the password.
    if let Err(e) = db.sessions_revoke_for_user(&user.id) {
        if e.is_busy() {
            return Err(LoginFailure::Busy);
        }
        warn!(error = %e, "failed to revoke sessions");
        return Err(LoginFailure::Response(internal_error()));
    }

    let (access_jwt, refresh_jwt) =
        issue_tokens(state, &user.id, &user.username, &user.groups, &user.roles).map_err(|e| {
            warn!(error = %e, "failed to issue tokens");
            LoginFailure::Response(internal_error())
        })?;

    let refresh_hash = hash_token(&refresh_jwt);
    let now = now_secs();
    if let Err(e) = db.refresh_token_store(&user.id, &refresh_hash, now + state.refresh_ttl as i64)
    {
        if e.is_busy() {
            return Err(LoginFailure::Busy);
        }
        warn!(error = %e, "failed to store refresh token");
        return Err(LoginFailure::Response(internal_error()));
    }

    if let Err(e) = db.user_set_password(&user.username, new_password) {
        if e.is_busy() {
            return Err(LoginFailure::Busy);
        }
        warn!(error = %e, "failed to set the new password");
        return Err(LoginFailure::Response(internal_error()));
    }

    info!(username = %user.username, ip = %peer_ip, "password changed");
    Ok((access_jwt, refresh_jwt))
}

fn issue_tokens(
    state: &AppState,
    user_id: &str,
    username: &str,
    groups: &[String],
    roles: &[String],
) -> anyhow::Result<(String, String)> {
    let now = now_secs();

    let access_claims = AccessClaims {
        iss: state.issuer.clone(),
        aud: state.audience.clone(),
        sub: user_id.to_string(),
        exp: now + state.access_ttl as i64,
        iat: now,
        jti: m6_auth::new_token_id(),
        username: username.to_string(),
        groups: groups.to_vec(),
        roles: roles.to_vec(),
    };

    let refresh_claims = RefreshClaims {
        iss: state.issuer.clone(),
        aud: state.audience.clone(),
        sub: user_id.to_string(),
        exp: now + state.refresh_ttl as i64,
        iat: now,
        jti: m6_auth::new_token_id(),
        username: username.to_string(),
        token_type: "refresh".to_string(),
    };

    let access_jwt = state.keys.jwt.encode_access(&access_claims)?;
    let refresh_jwt = state.keys.jwt.encode_refresh(&refresh_claims)?;
    Ok((access_jwt, refresh_jwt))
}

pub fn internal_error() -> RawResponse {
    RawResponse::new(500)
        .content_type("application/json")
        .body(r#"{"error":"internal_error"}"#)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::test_key_material;
    use crate::rate_limit::RateLimiter;

    /// A retried login carries the user the first attempt verified, so it must
    /// not run bcrypt again: a request with the wrong password issues tokens,
    /// which it can do only by skipping the verify.
    #[test]
    fn a_retried_login_does_not_verify_the_password_again() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let db = Db::open(&dir.path().join("auth.db")).expect("open the database");
        let user = db
            .user_create("alice", "correct_pass", &["user"])
            .expect("create the user");
        let state = AppState {
            keys: test_key_material(),
            access_ttl: 900,
            refresh_ttl: 2592000,
            issuer: "test.example.com".to_string(),
            audience: "test.example.com".to_string(),
            prefix: "/auth".to_string(),
            login_page: "/login".to_string(),
            change_password_page: "/change-password".to_string(),
            min_password_length: 12,
            rate_limiter: RefCell::new(RateLimiter::with_limits(5, 900)),
            account_delay_initial_secs: 1,
            account_delay_max_secs: 900,
            refresh_reuse_grace_secs: 10,
            webauthn: None,
            challenges: RefCell::new(crate::challenge::ChallengeStore::new(
                128,
                std::time::Duration::from_secs(300),
            )),
            passwordless: false,
        };
        let req = RawRequest {
            method: "POST".to_string(),
            path: "/auth/login".to_string(),
            query: None,
            version: "HTTP/1.1".to_string(),
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: br#"{"username":"alice","password":"wrong"}"#.to_vec(),
        };

        let answer = dispatch_login(&req, &state, &db, "192.0.2.1", Some(&user))
            .expect("a retry of a verified login is not busy");
        assert_eq!(
            answer.status, 200,
            "the retry skipped the verify and issued tokens"
        );
        let body = String::from_utf8_lossy(&answer.body);
        assert!(body.contains("access_token"), "no access token: {body}");
        assert!(body.contains("refresh_token"), "no refresh token: {body}");
    }

    /// A lock is transient and the credential may be valid, so `/check` must
    /// answer 503 and not a 401 that refuses a credential it did not judge.
    ///
    /// A real lock cannot reach this branch over the wire: every connection is
    /// in WAL mode, where a writer never blocks a reader. The classification
    /// is tested here, and the route's 401 for a dead credential over the wire.
    #[test]
    fn a_busy_database_error_is_503_not_401() {
        let busy = AuthError::Db(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(5),
            Some("database is locked".to_string()),
        ));
        assert_eq!(db_failure(busy).status, 503);

        let other = AuthError::Db(rusqlite::Error::InvalidQuery);
        assert_eq!(db_failure(other).status, 500);
    }
}
