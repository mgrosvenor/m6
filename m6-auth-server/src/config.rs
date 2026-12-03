use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct RawConfig {
    storage: StorageConfig,
    tokens: Option<TokensConfig>,
    keys: KeysConfig,
    rate_limit: Option<RateLimitConfig>,
    routes: Option<RawRoutesConfig>,
    password: Option<PasswordConfig>,
    passkey: Option<RawPasskeyConfig>,
}

#[derive(Debug, Deserialize)]
struct StorageConfig {
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokensConfig {
    access_ttl: Option<u64>,
    refresh_ttl: Option<u64>,
    issuer: Option<String>,
    audience: Option<String>,
    /// The seconds a refresh token already rotated may be presented again and
    /// still be answered with fresh tokens instead of judged reuse. The two
    /// tabs that refresh at once race this window.
    refresh_reuse_grace_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct KeysConfig {
    /// Required only by a process that serves the login routes, which sign.
    /// The check side reads the public key and never this one. A path, typed
    /// as one, because the key's bytes are never in the config.
    private_key: Option<PathBuf>,
    public_key: String,
}

#[derive(Debug, Deserialize, Default)]
struct RawRoutesConfig {
    prefix: Option<String>,
    login_page: Option<String>,
    change_password_page: Option<String>,
}

/// `[password]` — the only rule for a new password.
#[derive(Debug, Deserialize)]
struct PasswordConfig {
    min_password_length: Option<u32>,
}

/// `[passkey]` — the WebAuthn relying party and the ceremony bounds.
#[derive(Debug, Deserialize)]
struct RawPasskeyConfig {
    rp_id: Option<String>,
    rp_origins: Option<Vec<String>>,
    rp_origin: Option<String>,
    rp_name: Option<String>,
    passwordless: Option<bool>,
    challenge_ttl: Option<u64>,
}

/// The parsed passkey settings.
#[derive(Debug, Clone)]
pub struct PasskeyConfig {
    pub rp_id: String,
    pub rp_origins: Vec<String>,
    pub rp_name: String,
    pub passwordless: bool,
    pub challenge_ttl: u64,
}

/// The WebAuthn Level 3 recommended ceremony timeout: five minutes.
pub const DEFAULT_CHALLENGE_TTL: u64 = 300;
/// The seconds a refresh token already rotated may be presented again before
/// the reuse detection treats it as theft. Two tabs that refresh at once land
/// inside this window, and the racing one is answered rather than signed out.
pub const DEFAULT_REFRESH_REUSE_GRACE_SECS: u64 = 10;

/// `[routes]` — the paths this service serves and the pages it redirects to.
/// All have defaults, so an existing config keeps today's paths.
#[derive(Debug, Clone)]
pub struct Routes {
    /// The prefix of the login routes: `{prefix}/login`, `{prefix}/refresh`,
    /// `{prefix}/logout`, `{prefix}/password` and `{prefix}/public-key`. The
    /// check route is not under it.
    pub prefix: String,
    /// The page a failed login and a failed browser refresh redirect to.
    pub login_page: String,
    /// The page a login whose account must change its password first, and a
    /// failed password change, redirect to.
    pub change_password_page: String,
}

impl Routes {
    pub const DEFAULT_PREFIX: &str = "/auth";
    pub const DEFAULT_LOGIN_PAGE: &str = "/login";
    pub const DEFAULT_CHANGE_PASSWORD_PAGE: &str = "/change-password";

    /// Read `[routes]` alone, before the full config load. The route table the
    /// service serves is built from the prefix, and `Site::load_deferring_dump`
    /// needs that table before the rest of the config is read.
    pub fn load(config_path: &Path) -> Result<Self> {
        #[derive(Deserialize)]
        struct RoutesFile {
            routes: Option<RawRoutesConfig>,
        }
        let text = std::fs::read_to_string(config_path)
            .with_context(|| format!("reading config: {}", config_path.display()))?;
        let file: RoutesFile = toml::from_str(&text)
            .with_context(|| format!("parsing TOML: {}", config_path.display()))?;
        Self::from_raw(file.routes)
    }

    fn from_raw(raw: Option<RawRoutesConfig>) -> Result<Self> {
        let raw = raw.unwrap_or_default();
        Ok(Routes {
            prefix: validate_route_path(
                "[routes] prefix",
                raw.prefix
                    .unwrap_or_else(|| Self::DEFAULT_PREFIX.to_string()),
            )?,
            login_page: validate_route_path(
                "[routes] login_page",
                raw.login_page
                    .unwrap_or_else(|| Self::DEFAULT_LOGIN_PAGE.to_string()),
            )?,
            change_password_page: validate_route_path(
                "[routes] change_password_page",
                raw.change_password_page
                    .unwrap_or_else(|| Self::DEFAULT_CHANGE_PASSWORD_PAGE.to_string()),
            )?,
        })
    }
}

/// A path a route or a redirect uses. It must start with `/`, not end with
/// `/`, and carry no `?`, `#` or control character. A path that breaks these
/// would not match what a browser sends, or could smuggle a query or a
/// fragment into a redirect this service writes.
fn validate_route_path(setting: &str, value: String) -> Result<String> {
    if !value.starts_with('/') {
        return Err(anyhow!("{setting}: must start with \"/\": got \"{value}\""));
    }
    if value.ends_with('/') {
        return Err(anyhow!(
            "{setting}: must not end with \"/\": got \"{value}\""
        ));
    }
    if value.contains('?') || value.contains('#') {
        return Err(anyhow!(
            "{setting}: must not contain \"?\" or \"#\": got \"{value}\""
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(anyhow!(
            "{setting}: must not contain a control character: got \"{value}\""
        ));
    }
    Ok(value)
}

/// `[rate_limit]` — the login throttle, in the config rather than hard-coded.
///
/// It was two `const`s in `rate_limit.rs`, which meant a deployment that needed
/// a different budget had to be recompiled, and a test suite that logs in
/// repeatedly had no way to ask for room. See `rate_limit::RateLimiter`.
#[derive(Debug, Deserialize)]
struct RateLimitConfig {
    max_attempts: Option<u32>,
    window_secs: Option<u64>,
    account_delay_initial_secs: Option<u64>,
    account_delay_max_secs: Option<u64>,
}

/// The account lock's two defaults: each consecutive failed password doubles
/// the delay from one second, capped at 15 minutes. The lock lives in the auth
/// database, so a restart forgets nothing, and it ends when the delay passes,
/// when a login succeeds, or when `m6-auth-cli user unlock` clears it.
pub const DEFAULT_ACCOUNT_DELAY_INITIAL_SECS: u64 = 1;
pub const DEFAULT_ACCOUNT_DELAY_MAX_SECS: u64 = 900;
/// The smallest number of characters a new password may have, per NIST
/// 800-63B. No composition rule beyond length is applied.
pub const DEFAULT_MIN_PASSWORD_LENGTH: u32 = 12;

/// Parsed and validated auth server configuration.
/// `[log]` is deliberately absent: `m6_core::site` resolves it for every
/// service, from the same file, with the same precedence (site.toml, then the
/// service config's `[log]`, then `--log-level`). Two parsers for one section
/// is how they drift.
pub struct AuthConfig {
    /// Absolute: see m6_core::config::secret_path.
    pub db_path: PathBuf,
    pub access_ttl: u64,  // seconds
    pub refresh_ttl: u64, // seconds
    pub issuer: String,
    /// The deployment the tokens are minted for, and the `aud` every token
    /// carries. The issuer when the config names no audience.
    pub audience: String,
    /// Absolute, as db_path is. `None` when the config names no private key,
    /// which only the check side may do.
    pub private_key_path: Option<PathBuf>,
    pub public_key_path: PathBuf,
    /// Failed logins allowed per IP per `rate_limit_window_secs`.
    pub rate_limit_max_attempts: u32,
    pub rate_limit_window_secs: u64,
    /// The growing per-account delay: the first failed password locks the
    /// account for `account_delay_initial_secs`, each further consecutive
    /// failure doubles it up to `account_delay_max_secs`. Keyed by username in
    /// the auth database, so it survives a restart, unlike the per-IP budget.
    pub account_delay_initial_secs: u64,
    pub account_delay_max_secs: u64,
    /// The smallest number of characters a new password may have.
    pub min_password_length: u32,
    /// The seconds a refresh token already rotated may be presented again
    /// before the reuse detection treats it as theft.
    pub refresh_reuse_grace_secs: u64,
    pub routes: Routes,
    /// The WebAuthn relying party and the ceremony bounds, `None` when the
    /// config names no `[passkey]` section, in which case the passkey routes
    /// answer 404.
    pub passkey: Option<PasskeyConfig>,
}

impl AuthConfig {
    /// Every path in the file is absolute.
    pub fn load(config_path: &Path, site_toml: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(config_path)
            .with_context(|| format!("reading config: {}", config_path.display()))?;

        let raw: RawConfig = toml::from_str(&text)
            .with_context(|| format!("parsing TOML: {}", config_path.display()))?;

        let db_path_str = raw
            .storage
            .path
            .ok_or_else(|| anyhow!("[storage] path is required"))?;
        if db_path_str.is_empty() {
            return Err(anyhow!("[storage] path must not be empty"));
        }
        let db_path = m6_core::config::secret_path("[storage] path", &db_path_str)?;

        let tokens = raw.tokens.unwrap_or(TokensConfig {
            access_ttl: None,
            refresh_ttl: None,
            issuer: None,
            audience: None,
            refresh_reuse_grace_secs: None,
        });

        let access_ttl = tokens.access_ttl.unwrap_or(900);
        let refresh_ttl = tokens.refresh_ttl.unwrap_or(2_592_000);
        let refresh_reuse_grace_secs = tokens
            .refresh_reuse_grace_secs
            .unwrap_or(DEFAULT_REFRESH_REUSE_GRACE_SECS);

        // The issuer is the deployment's name, taken from `[tokens] issuer`
        // and then from `[site] domain` in the site's `site.toml`. A config
        // that names neither stops the start: a token minted for one deployment
        // must not verify at another, and a default would name every deployment
        // the same thing.
        let issuer = match tokens.issuer {
            Some(issuer) => issuer,
            None => try_issuer_from_site_toml(site_toml).ok_or_else(|| {
                anyhow!(
                    "[tokens] issuer: no issuer is set and {} has no [site] domain: set [tokens] issuer to the deployment's name, or set [site] domain in that file",
                    site_toml.display()
                )
            })?,
        };
        // The audience is the deployment's own name, and the issuer is that name
        // when the config names no separate one.
        let audience = tokens.audience.unwrap_or_else(|| issuer.clone());

        let private_key_path = raw
            .keys
            .private_key
            .as_deref()
            .map(|path| m6_core::config::secret_path("[keys] private_key", &path.to_string_lossy()))
            .transpose()?;
        let public_key_path =
            m6_core::config::secret_path("[keys] public_key", &raw.keys.public_key)?;

        let rl = raw.rate_limit.unwrap_or(RateLimitConfig {
            max_attempts: None,
            window_secs: None,
            account_delay_initial_secs: None,
            account_delay_max_secs: None,
        });
        let rate_limit_max_attempts = rl
            .max_attempts
            .unwrap_or(crate::rate_limit::DEFAULT_MAX_ATTEMPTS);
        let rate_limit_window_secs = rl
            .window_secs
            .unwrap_or(crate::rate_limit::DEFAULT_WINDOW_SECS);
        let account_delay_initial_secs = rl
            .account_delay_initial_secs
            .unwrap_or(DEFAULT_ACCOUNT_DELAY_INITIAL_SECS);
        let account_delay_max_secs = rl
            .account_delay_max_secs
            .unwrap_or(DEFAULT_ACCOUNT_DELAY_MAX_SECS);

        let routes = Routes::from_raw(raw.routes)?;

        let min_password_length = raw
            .password
            .and_then(|p| p.min_password_length)
            .unwrap_or(DEFAULT_MIN_PASSWORD_LENGTH);

        let passkey = parse_passkey(raw.passkey)?;

        Ok(AuthConfig {
            db_path,
            access_ttl,
            refresh_ttl,
            issuer,
            audience,
            private_key_path,
            public_key_path,
            rate_limit_max_attempts,
            rate_limit_window_secs,
            account_delay_initial_secs,
            account_delay_max_secs,
            min_password_length,
            refresh_reuse_grace_secs,
            routes,
            passkey,
        })
    }
}

/// Parse `[passkey]`, applying the defaults. `None` when the config names no
/// `[passkey]` section, so a deployment that has not set passkeys up keeps the
/// password login and no passkey route. The relying-party id and origin have
/// no default: a passkey is bound to one site, and a default would mint
/// passkeys for the wrong site. The id is checked against the origin when the
/// ceremony engine is built, at start, not here.
fn parse_passkey(raw: Option<RawPasskeyConfig>) -> Result<Option<PasskeyConfig>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let rp_id = raw
        .rp_id
        .ok_or_else(|| anyhow!("[passkey] rp_id is required: the relying-party id of the site"))?;
    // `rp_origins` is the list a site that serves one name on several hosts
    // names. The single `rp_origin` is accepted for a config written before the
    // list existed and means the one-entry list.
    let rp_origins = match (raw.rp_origins, raw.rp_origin) {
        (Some(origins), None) => origins,
        (None, Some(origin)) => vec![origin],
        (Some(_), Some(_)) => {
            return Err(anyhow!(
                "[passkey] names both rp_origins and rp_origin; keep only rp_origins"
            ))
        }
        (None, None) => {
            return Err(anyhow!(
                "[passkey] rp_origins is required: the origins the ceremony runs on"
            ))
        }
    };
    if rp_id.is_empty() || rp_origins.is_empty() || rp_origins.iter().any(|o| o.is_empty()) {
        return Err(anyhow!("[passkey] rp_id and rp_origins must not be empty"));
    }
    Ok(Some(PasskeyConfig {
        rp_name: raw.rp_name.unwrap_or_else(|| rp_id.clone()),
        passwordless: raw.passwordless.unwrap_or(false),
        challenge_ttl: raw.challenge_ttl.unwrap_or(DEFAULT_CHALLENGE_TTL),
        rp_id,
        rp_origins,
    }))
}

fn try_issuer_from_site_toml(site_toml: &Path) -> Option<String> {
    let text = std::fs::read_to_string(site_toml).ok()?;
    let val: toml::Value = text.parse().ok()?;
    val.get("site")?
        .get("domain")?
        .as_str()
        .map(|s| s.to_string())
}
