use anyhow::{bail, Context, Result};
use m6_auth::{
    jwt::{hash_token, now_secs, AccessClaims, JwtEngine},
    Db, LOG_USERNAME_MAX_CHARS,
};
use m6_core::log::{clean_log_field, info};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process;

// ── Config ────────────────────────────────────────────────────────────────────

#[derive(Deserialize, Default)]
struct Config {
    storage: StorageConfig,
    tokens: Option<TokensConfig>,
    keys: Option<KeysConfig>,
}

#[derive(Deserialize, Default)]
struct StorageConfig {
    path: String,
}

#[derive(Deserialize, Default)]
struct TokensConfig {
    issuer: Option<String>,
    audience: Option<String>,
}

#[derive(Deserialize, Default)]
struct KeysConfig {
    /// A path, typed as one, because the key's bytes are never in the config.
    /// Optional: a check-only config names only `public_key`, and a user or group
    /// command reads such a config without needing to sign anything.
    #[serde(default)]
    private_key: PathBuf,
    public_key: String,
}

struct ParsedConfig {
    db_path: PathBuf,
    issuer: String,
    audience: String,
    private_key_path: Option<PathBuf>,
    public_key_path: Option<PathBuf>,
}

fn load_config(config_path: &str) -> Result<ParsedConfig> {
    let p = Path::new(config_path);
    if !p.exists() {
        bail!("config file not found: {}", config_path);
    }
    let raw = std::fs::read_to_string(p)
        .with_context(|| format!("reading config file: {}", config_path))?;
    let cfg: Config =
        toml::from_str(&raw).with_context(|| format!("parsing config file: {}", config_path))?;

    if cfg.storage.path.is_empty() {
        bail!("config missing [storage] path");
    }
    let db_path = m6_core::config::secret_path("[storage] path", &cfg.storage.path)?;

    // The issuer is the deployment's name and it has no default: a token minted
    // for one deployment must not verify at another. This tool reads no
    // site.toml, so the fallback to `[site] domain` is the service's alone and
    // the config must name the issuer here.
    let Some(issuer) = cfg.tokens.as_ref().and_then(|t| t.issuer.clone()) else {
        bail!(
            "[tokens] issuer: no issuer is set, and this tool reads no site.toml: set [tokens] issuer to the deployment's name"
        );
    };
    let audience = cfg
        .tokens
        .as_ref()
        .and_then(|t| t.audience.clone())
        .unwrap_or_else(|| issuer.clone());

    let (private_key_path, public_key_path) = match cfg.keys {
        Some(k) if !k.private_key.as_os_str().is_empty() => (
            Some(m6_core::config::secret_path(
                "[keys] private_key",
                &k.private_key.to_string_lossy(),
            )?),
            Some(m6_core::config::secret_path(
                "[keys] public_key",
                &k.public_key,
            )?),
        ),
        _ => (None, None),
    };

    Ok(ParsedConfig {
        db_path,
        issuer,
        audience,
        private_key_path,
        public_key_path,
    })
}

// ── Password prompting ────────────────────────────────────────────────────────

/// One password, from exactly one source: `--password`, `--password-stdin`
/// or an interactive prompt. The three are mutually exclusive.
fn get_password(pw_flag: Option<&str>, stdin_flag: bool, confirm: bool) -> Result<String> {
    match (pw_flag, stdin_flag) {
        (Some(_), true) => {
            bail!("--password and --password-stdin are mutually exclusive");
        }
        (Some(pw), false) => Ok(pw.to_string()),
        (None, true) => read_password_stdin(),
        (None, false) => {
            let pw = rpassword::prompt_password("Password: ").context("reading password")?;
            if confirm {
                let pw2 = rpassword::prompt_password("Confirm password: ")
                    .context("reading password confirmation")?;
                if pw != pw2 {
                    bail!("passwords do not match");
                }
            }
            Ok(pw)
        }
    }
}

/// Read one password line from stdin, the way `docker login --password-stdin`
/// does. The pipe carries the password and its trailing newline, so the
/// newline is the pipe's terminator, not part of the password. Strip `\n`
/// then an optional `\r` (CRLF input). An empty line is refused, and the
/// bytes are never written to stdout, stderr or the log.
fn read_password_stdin() -> Result<String> {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .context("reading password from stdin")?;
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    if line.is_empty() {
        bail!("password from stdin is empty");
    }
    Ok(line)
}

// ── Output helpers ────────────────────────────────────────────────────────────

fn format_timestamp(ts: i64) -> String {
    // Simple formatting: convert unix timestamp to UTC date/time string
    // We do this without external crates by hand-rolling basic math
    let secs = ts as u64;
    // Days since epoch
    let days = secs / 86400;
    let rem_secs = secs % 86400;
    let hh = rem_secs / 3600;
    let mm = (rem_secs % 3600) / 60;
    let ss = rem_secs % 60;

    // Gregorian calendar computation
    let (year, month, day) = days_to_ymd(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        year, month, day, hh, mm, ss
    )
}

fn days_to_ymd(days: u64) -> (u64, u64, u64) {
    // Algorithm from http://howardhinnant.github.io/date_algorithms.html
    let z = days + 719468;
    let era = z / 146097;
    let doe = z % 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

// ── Usage ─────────────────────────────────────────────────────────────────────

fn print_usage() {
    eprintln!("Usage: m6-auth-cli <config> <entity> <command> [args] [flags]");
    eprintln!("       m6-auth-cli --version | --version-full");
    eprintln!();
    eprintln!("User commands:");
    eprintln!("  m6-auth-cli <config> user ls [--json]");
    eprintln!("  m6-auth-cli <config> user add <username> [--role <role>]... [--password <pw> | --password-stdin] [--must-change-password]");
    eprintln!("  m6-auth-cli <config> user del <username>");
    eprintln!("  m6-auth-cli <config> user passwd <username> [--password <pw> | --password-stdin]");
    eprintln!("  m6-auth-cli <config> user unlock <username>");
    eprintln!("  m6-auth-cli <config> user roles <username> [--set <role>]... [--unset <role>]...");
    eprintln!("  m6-auth-cli <config> user passkey-enrol <username> [--ttl-secs <n>]");
    eprintln!();
    eprintln!("Group commands:");
    eprintln!("  m6-auth-cli <config> group ls [--json]");
    eprintln!("  m6-auth-cli <config> group add <name>");
    eprintln!("  m6-auth-cli <config> group del <name>");
    eprintln!("  m6-auth-cli <config> group member ls <group> [--json]");
    eprintln!("  m6-auth-cli <config> group member add <group> <username>");
    eprintln!("  m6-auth-cli <config> group member del <group> <username>");
    eprintln!();
    eprintln!("API token commands:");
    eprintln!("  m6-auth-cli <config> token create <username> [--name <name>] [--ttl-days <days>]");
    eprintln!("  m6-auth-cli <config> token ls <username> [--json]");
    eprintln!("  m6-auth-cli <config> token revoke <token-id>");
    eprintln!();
    eprintln!("Session commands:");
    eprintln!("  m6-auth-cli <config> sessions revoke-all");
    eprintln!();
    eprintln!("  Tokens require [keys] private_key and public_key in the config.");
    eprintln!("  Every path in the config is absolute.");
}

// ── Argument parsing helpers ──────────────────────────────────────────────────

/// Collect all values for a repeated flag, e.g. `--role admin --role user`
fn collect_flag_values<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
    let mut vals = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag && i + 1 < args.len() {
            vals.push(args[i + 1].as_str());
            i += 2;
            continue;
        }
        i += 1;
    }
    vals
}

/// Get the single value for a flag, returning None if absent.
fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag && i + 1 < args.len() {
            return Some(args[i + 1].as_str());
        }
        i += 1;
    }
    None
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

// ── Commands ──────────────────────────────────────────────────────────────────

fn cmd_user_ls(db: &Db, args: &[String]) -> Result<()> {
    let json = has_flag(args, "--json");
    let users = db.user_list()?;
    if json {
        let out = serde_json::to_string(&users)?;
        println!("{}", out);
    } else {
        println!("{:<16} {:<24} CREATED", "USERNAME", "ROLES");
        for u in &users {
            let roles = u.roles.join(",");
            let created = format_timestamp(u.created_at);
            println!("{:<16} {:<24} {}", u.username, roles, created);
        }
    }
    Ok(())
}

fn cmd_user_add(db: &Db, args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: user add <username> [--role <role>]... [--password <pw> | --password-stdin] [--must-change-password]");
    }
    let username = &args[0];
    let roles = collect_flag_values(args, "--role");
    let pw_flag = flag_value(args, "--password");
    let pw_stdin = has_flag(args, "--password-stdin");
    let password = get_password(pw_flag, pw_stdin, true)?;
    let must_change = has_flag(args, "--must-change-password");

    match db.user_create_with_must_change(username, &password, &roles, must_change) {
        Ok(_) => {
            eprintln!("user '{}' created", username);
            Ok(())
        }
        Err(m6_auth::AuthError::UserExists(_)) => {
            bail!("username '{}' already exists", username);
        }
        Err(e) => Err(e.into()),
    }
}

fn cmd_user_del(db: &Db, args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: user del <username>");
    }
    let username = &args[0];
    match db.user_delete(username) {
        Ok(()) => {
            eprintln!("user '{}' deleted", username);
            Ok(())
        }
        Err(m6_auth::AuthError::UserNotFound(_)) => {
            bail!("user '{}' not found", username);
        }
        Err(e) => Err(e.into()),
    }
}

fn cmd_user_passwd(db: &Db, args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: user passwd <username> [--password <pw> | --password-stdin]");
    }
    let username = &args[0];
    let pw_flag = flag_value(args, "--password");
    let pw_stdin = has_flag(args, "--password-stdin");
    let password = get_password(pw_flag, pw_stdin, true)?;

    match db.user_set_password(username, &password) {
        Ok(()) => {
            // A password change is the operator's gesture to end a believed
            // stolen session, so every refresh token of that user goes with it.
            // The user's id is what the token store is keyed by.
            if let Some(user) = db.user_get(username)? {
                db.refresh_tokens_revoke_all(&user.id)?;
            }
            info!(
                username = clean_log_field(username, LOG_USERNAME_MAX_CHARS),
                "user password changed"
            );
            eprintln!("password updated for '{}'", username);
            Ok(())
        }
        Err(m6_auth::AuthError::UserNotFound(_)) => {
            bail!("user '{}' not found", username);
        }
        Err(e) => Err(e.into()),
    }
}

/// `user unlock` ends an account's lock and resets its failure count, the
/// operator's manual way back in without waiting for the lock to expire.
fn cmd_user_unlock(db: &Db, args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: user unlock <username>");
    }
    let username = &args[0];
    // Name the error when the user does not exist, rather than silently
    // deleting nothing.
    if db.user_get(username)?.is_none() {
        bail!("user '{}' not found", username);
    }
    db.account_lock_unlock(username)?;
    info!(
        username = clean_log_field(username, LOG_USERNAME_MAX_CHARS),
        "user unlocked"
    );
    eprintln!("user '{}' unlocked", username);
    Ok(())
}

fn cmd_user_roles(db: &Db, args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: user roles <username> [--set <role>]... [--unset <role>]...");
    }
    let username = &args[0];
    let set_roles = collect_flag_values(args, "--set");
    let unset_roles = collect_flag_values(args, "--unset");

    if set_roles.is_empty() && unset_roles.is_empty() {
        // Just display current roles
        match db.user_get(username)? {
            None => bail!("user '{}' not found", username),
            Some(u) => {
                println!("{}", u.roles.join(","));
            }
        }
        return Ok(());
    }

    // Get current user
    let user = match db.user_get(username)? {
        None => bail!("user '{}' not found", username),
        Some(u) => u,
    };

    // Compute new roles: start with current, apply set/unset
    let mut roles: Vec<String> = user.roles.clone();

    for r in &set_roles {
        let rs = r.to_string();
        if !roles.contains(&rs) {
            roles.push(rs);
        }
    }
    for r in &unset_roles {
        roles.retain(|x| x != r);
    }

    let roles_ref: Vec<&str> = roles.iter().map(|s| s.as_str()).collect();
    match db.user_set_roles(username, &roles_ref) {
        Ok(()) => {
            eprintln!("roles updated for '{}'", username);
            Ok(())
        }
        Err(m6_auth::AuthError::UserNotFound(_)) => {
            bail!("user '{}' not found", username);
        }
        Err(e) => Err(e.into()),
    }
}

/// `user passkey-enrol` issues a single-use, short-lived enrolment code that
/// lets the user register one passkey. The code is printed once and stored only
/// as its SHA-256 hash, the same rule the token tables follow.
fn cmd_user_passkey_enrol(db: &Db, args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: user passkey-enrol <username> [--ttl-secs <n>]");
    }
    let username = &args[0];
    let ttl_secs: i64 = flag_value(args, "--ttl-secs")
        .map(|v| v.parse::<i64>().context("--ttl-secs must be a number"))
        .transpose()?
        .unwrap_or(900);
    if ttl_secs <= 0 {
        bail!("--ttl-secs must be positive");
    }

    let user = match db.user_get(username)? {
        Some(user) => user,
        None => bail!("user '{}' not found", username),
    };

    // A 256-bit random code, hashed at rest. Its length is no burden: the
    // operator pastes it to the user, who pastes it into the register form.
    let code = m6_core::random::random_hex_token::<32>();
    let code_hash = m6_auth::jwt::hash_token(&code);
    let expires_at = m6_auth::jwt::now_secs() + ttl_secs;
    db.enrolment_code_issue(&user.id, &code_hash, expires_at)?;

    info!(
        username = clean_log_field(username, LOG_USERNAME_MAX_CHARS),
        expires_in_s = ttl_secs,
        "passkey enrolment code issued"
    );
    eprintln!(
        "passkey enrolment code for '{}' (expires in {} seconds):",
        username, ttl_secs
    );
    eprintln!("Save this code — it will not be shown again:");
    println!("{}", code);
    Ok(())
}

fn cmd_group_ls(db: &Db, args: &[String]) -> Result<()> {
    let json = has_flag(args, "--json");
    let groups = db.group_list()?;
    if json {
        let out = serde_json::to_string(&groups)?;
        println!("{}", out);
    } else {
        println!("{:<16} MEMBERS", "GROUP");
        for g in &groups {
            println!("{:<16} {}", g.name, g.members.len());
        }
    }
    Ok(())
}

fn cmd_group_add(db: &Db, args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: group add <name>");
    }
    let name = &args[0];
    match db.group_create(name) {
        Ok(_) => {
            eprintln!("group '{}' created", name);
            Ok(())
        }
        Err(m6_auth::AuthError::GroupExists(_)) => {
            bail!("group '{}' already exists", name);
        }
        Err(e) => Err(e.into()),
    }
}

fn cmd_group_del(db: &Db, args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: group del <name>");
    }
    let name = &args[0];
    match db.group_delete(name) {
        Ok(()) => {
            eprintln!("group '{}' deleted", name);
            Ok(())
        }
        Err(m6_auth::AuthError::GroupNotFound(_)) => {
            bail!("group '{}' not found", name);
        }
        Err(e) => Err(e.into()),
    }
}

fn cmd_group_member_ls(db: &Db, args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: group member ls <group> [--json]");
    }
    let group = &args[0];
    let json = has_flag(args, "--json");

    let members = match db.group_members(group) {
        Ok(m) => m,
        Err(m6_auth::AuthError::GroupNotFound(_)) => {
            bail!("group '{}' not found", group);
        }
        Err(e) => return Err(e.into()),
    };

    if json {
        let out = serde_json::to_string(&members)?;
        println!("{}", out);
    } else {
        println!("{:<16} ROLES", "USERNAME");
        for u in &members {
            let roles = u.roles.join(",");
            println!("{:<16} {}", u.username, roles);
        }
    }
    Ok(())
}

fn cmd_group_member_add(db: &Db, args: &[String]) -> Result<()> {
    if args.len() < 2 {
        bail!("usage: group member add <group> <username>");
    }
    let group = &args[0];
    let username = &args[1];
    match db.group_member_add(group, username) {
        Ok(()) => {
            eprintln!("user '{}' added to group '{}'", username, group);
            Ok(())
        }
        Err(m6_auth::AuthError::GroupNotFound(_)) => {
            bail!("group '{}' not found", group);
        }
        Err(m6_auth::AuthError::UserNotFound(_)) => {
            bail!("user '{}' not found", username);
        }
        Err(e) => Err(e.into()),
    }
}

fn cmd_group_member_del(db: &Db, args: &[String]) -> Result<()> {
    if args.len() < 2 {
        bail!("usage: group member del <group> <username>");
    }
    let group = &args[0];
    let username = &args[1];
    match db.group_member_remove(group, username) {
        Ok(()) => {
            eprintln!("user '{}' removed from group '{}'", username, group);
            Ok(())
        }
        Err(m6_auth::AuthError::GroupNotFound(_)) => {
            bail!("group '{}' not found", group);
        }
        Err(m6_auth::AuthError::UserNotFound(_)) => {
            bail!("user '{}' not found", username);
        }
        Err(e) => Err(e.into()),
    }
}

fn cmd_token_create(db: &Db, cfg: &ParsedConfig, args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: token create <username> [--name <name>] [--ttl-days <days>]");
    }
    let username = &args[0];
    let name = flag_value(args, "--name").unwrap_or("api-token");
    let ttl_days: u64 = flag_value(args, "--ttl-days")
        .map(|v| v.parse::<u64>().context("--ttl-days must be a number"))
        .transpose()?
        .unwrap_or(365);

    let private_key_path = cfg.private_key_path.clone();

    let private_key_path = private_key_path
        .ok_or_else(|| anyhow::anyhow!("config missing [keys] section — cannot mint tokens"))?;
    let public_key_path = cfg
        .public_key_path
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("config missing [keys] section — cannot mint tokens"))?;

    let private_pem = std::fs::read_to_string(&private_key_path)
        .with_context(|| format!("reading private key: {}", private_key_path.display()))?;
    let public_pem = std::fs::read_to_string(public_key_path)
        .with_context(|| format!("reading public key: {}", public_key_path.display()))?;

    let engine = JwtEngine::new(
        &private_pem,
        &public_pem,
        cfg.issuer.clone(),
        cfg.audience.clone(),
    )
    .context("loading JWT keys")?;

    let user = db
        .user_get(username)?
        .ok_or_else(|| anyhow::anyhow!("user '{}' not found", username))?;

    let now = now_secs();
    let ttl_secs = (ttl_days * 86400) as i64;
    let exp = now + ttl_secs;

    let claims = AccessClaims {
        iss: cfg.issuer.clone(),
        aud: cfg.audience.clone(),
        sub: user.id.clone(),
        exp,
        iat: now,
        jti: m6_auth::new_token_id(),
        username: user.username.clone(),
        groups: user.groups.clone(),
        roles: user.roles.clone(),
    };

    let token = engine.encode_api(&claims).context("encoding JWT")?;
    let token_hash = hash_token(&token);

    db.api_token_create(&user.id, &user.username, name, &token_hash, exp)?;

    let expires_str = format_timestamp(exp);
    eprintln!(
        "API token created for '{}' (expires {})",
        username, expires_str
    );
    eprintln!("Save this token — it will not be shown again:");
    println!("{}", token);
    Ok(())
}

fn cmd_token_ls(db: &Db, args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: token ls <username> [--json]");
    }
    let username = &args[0];
    let json = has_flag(args, "--json");

    let tokens = match db.api_token_list(username) {
        Ok(t) => t,
        Err(m6_auth::AuthError::UserNotFound(_)) => bail!("user '{}' not found", username),
        Err(e) => return Err(e.into()),
    };

    if json {
        println!("{}", serde_json::to_string(&tokens)?);
    } else {
        println!("{:<36} {:<20} {:<22} EXPIRES", "ID", "NAME", "CREATED");
        for t in &tokens {
            let created = format_timestamp(t.created_at);
            let expires = format_timestamp(t.expires_at);
            println!("{:<36} {:<20} {:<22} {}", t.id, t.name, created, expires);
        }
        if tokens.is_empty() {
            eprintln!("no API tokens for '{}'", username);
        }
    }
    Ok(())
}

fn cmd_token_revoke(db: &Db, args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: token revoke <token-id>");
    }
    let token_id = &args[0];
    match db.api_token_revoke(token_id) {
        Ok(()) => {
            eprintln!(
                "token '{}' revoked: it is refused at the next check",
                token_id
            );
            Ok(())
        }
        Err(m6_auth::AuthError::ApiTokenNotFound(_)) => bail!("token '{}' not found", token_id),
        Err(e) => Err(e.into()),
    }
}

fn cmd_sessions_revoke_all(db: &Db) -> Result<()> {
    let deleted = db.sessions_revoke_all()?;
    eprintln!("all refresh tokens revoked: {deleted} row(s) deleted");
    eprintln!(
        "interim form: the auth generation, the new epoch and list key, and the cache \
         acknowledgement arrive with the token-rules step, and this version holds no \
         decision list on any node"
    );
    Ok(())
}

// ── Main ──────────────────────────────────────────────────────────────────────

fn run() -> Result<()> {
    let raw_args: Vec<String> = std::env::args().collect();

    if raw_args.len() < 4 {
        print_usage();
        process::exit(2);
    }

    let config_path = &raw_args[1];
    let entity = &raw_args[2];
    let command = &raw_args[3];
    let rest: Vec<String> = raw_args[4..].to_vec();

    // Load config and open db
    let cfg = load_config(config_path).map_err(|e| anyhow::anyhow!("__config_error__: {}", e))?;

    // Ensure parent directory exists
    if let Some(parent) = cfg.db_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating db directory: {}", parent.display()))?;
        }
    }

    let db = Db::open(&cfg.db_path).context("opening database")?;

    match entity.as_str() {
        "user" => match command.as_str() {
            "ls" => cmd_user_ls(&db, &rest)?,
            "add" => cmd_user_add(&db, &rest)?,
            "del" => cmd_user_del(&db, &rest)?,
            "passwd" => cmd_user_passwd(&db, &rest)?,
            "unlock" => cmd_user_unlock(&db, &rest)?,
            "roles" => cmd_user_roles(&db, &rest)?,
            "passkey-enrol" => cmd_user_passkey_enrol(&db, &rest)?,
            other => {
                eprintln!("error: unknown user command: {}", other);
                print_usage();
                process::exit(2);
            }
        },
        "group" => match command.as_str() {
            "ls" => cmd_group_ls(&db, &rest)?,
            "add" => cmd_group_add(&db, &rest)?,
            "del" => cmd_group_del(&db, &rest)?,
            "member" => {
                // group member <subcommand> [args]
                if rest.is_empty() {
                    eprintln!("error: missing group member subcommand");
                    print_usage();
                    process::exit(2);
                }
                let subcmd = &rest[0];
                let sub_rest: Vec<String> = rest[1..].to_vec();
                match subcmd.as_str() {
                    "ls" => cmd_group_member_ls(&db, &sub_rest)?,
                    "add" => cmd_group_member_add(&db, &sub_rest)?,
                    "del" => cmd_group_member_del(&db, &sub_rest)?,
                    other => {
                        eprintln!("error: unknown group member subcommand: {}", other);
                        print_usage();
                        process::exit(2);
                    }
                }
            }
            other => {
                eprintln!("error: unknown group command: {}", other);
                print_usage();
                process::exit(2);
            }
        },
        "token" => match command.as_str() {
            "create" => cmd_token_create(&db, &cfg, &rest)?,
            "ls" => cmd_token_ls(&db, &rest)?,
            "revoke" => cmd_token_revoke(&db, &rest)?,
            other => {
                eprintln!("error: unknown token command: {}", other);
                print_usage();
                process::exit(2);
            }
        },
        "sessions" => match command.as_str() {
            "revoke-all" => cmd_sessions_revoke_all(&db)?,
            other => {
                eprintln!("error: unknown sessions command: {}", other);
                print_usage();
                process::exit(2);
            }
        },
        other => {
            eprintln!("error: unknown entity: {}", other);
            print_usage();
            process::exit(2);
        }
    }

    Ok(())
}

fn main() {
    // `--version` and `--version-full` answer before the config, the entity
    // and the subcommand are required. The auth list includes m6-auth.
    m6_core::version_flags!(m6_auth::build_info::linked());

    // Open the structured log on stdout so a security-relevant command (user
    // passwd, user unlock) records its audit line.
    if let Err(e) = m6_core::log::init(m6_core::log::Level::Info) {
        eprintln!("error: opening the log: {e}");
        process::exit(1);
    }

    let result = run();
    let _ = m6_core::log::stop();

    match result {
        Ok(()) => {}
        Err(e) => {
            let msg = e.to_string();
            // config errors → exit 2
            if msg.starts_with("__config_error__:") {
                let clean = msg.trim_start_matches("__config_error__: ");
                eprintln!("error: {}", clean);
                process::exit(2);
            }
            // everything else → exit 1
            eprintln!("error: {}", e);
            process::exit(1);
        }
    }
}
