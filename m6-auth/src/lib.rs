pub mod build_info;
pub mod jwt;
#[cfg(feature = "webauthn")]
pub mod webauthn;

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;
use uuid::Uuid;

/// A new identifier for a token's `jti`.
///
/// One place makes these, so an access token, an API token and a refresh token
/// all name one mint the same way. At this tip nothing looks the value up: the
/// row that can end a token is part of the shelved token-rules work.
pub fn new_token_id() -> String {
    Uuid::new_v4().to_string()
}

/// The most characters a username contributes to one log field. Shared by the
/// auth server and the CLI so the two truncate the same way.
pub const LOG_USERNAME_MAX_CHARS: usize = 64;

// ── Types ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub username: String,
    pub roles: Vec<String>,
    pub groups: Vec<String>, // populated by queries that join memberships
    pub created_at: i64,
    /// Whether the next login must change the password before a normal
    /// session is issued.
    pub must_change_password: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    pub name: String,
    pub members: Vec<String>, // usernames, populated by queries that join memberships
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiToken {
    pub id: String,
    pub user_id: String,
    pub username: String,
    pub name: String,
    pub created_at: i64,
    pub expires_at: i64,
}

/// One passkey row: the credential id, the user's label, the serialised
/// WebAuthn `Passkey` and the creation time.
///
/// The serialised `Passkey` holds the public key, the sign counter and the
/// transports. The credential id is the row key, and the user id is the
/// WebAuthn user handle, which the account's own UUID.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PasskeyRecord {
    pub cred_id: String,
    pub name: String,
    pub credential: String,
    pub created_at: i64,
}

/// One account's lock state: how many consecutive failures it has, and the
/// Unix time the lock ends (0 when not locked). Stored in `account_locks`, so
/// a restart forgets nothing.
///
/// The lock is a growing delay, not a fixed 24 hours: each consecutive failure
/// doubles the delay from `[rate_limit] account_delay_initial_secs` up to
/// `account_delay_max_secs`. A correct password clears the count, so the
/// owner's own address can always get back in after the short window, and an
/// attacker cannot hold the account shut for a day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountLock {
    pub failures: u32,
    pub locked_until: i64,
    /// The Unix time of the most recent recorded failure. A failure within
    /// `account_delay_max_secs` of this is consecutive; one after the whole
    /// window has passed restarts the series.
    pub last_failure_at: i64,
}

impl AccountLock {
    /// Whether the account is locked right now.
    pub fn is_locked(&self, now: i64) -> bool {
        self.locked_until > now
    }
}

/// The delay one failed password buys: `initial_secs` doubled per consecutive
/// failure, capped at `max_secs`. `failures` is the count this failure brings
/// the account to, so the first failure delays one interval, the second two,
/// the third four and so on. The doubling is a saturating shift, so a count
/// past 63 cannot wrap the cap into a short lock.
fn progressive_delay(initial_secs: u64, max_secs: u64, failures: u32) -> u64 {
    let initial = initial_secs.max(1);
    let cap = max_secs.max(initial);
    let shift = failures.saturating_sub(1).min(63);
    let doubled = initial.saturating_mul(1u64 << shift);
    doubled.min(cap)
}

// ── Error type ───────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("user not found: {0}")]
    UserNotFound(String),

    #[error("username already exists: {0}")]
    UserExists(String),

    #[error("group not found: {0}")]
    GroupNotFound(String),

    #[error("group already exists: {0}")]
    GroupExists(String),

    #[error("api token not found: {0}")]
    ApiTokenNotFound(String),

    #[error("passkey not found: {0}")]
    PasskeyNotFound(String),

    #[error("roles column for user {0} is not valid JSON: {1}")]
    Roles(String, serde_json::Error),

    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),

    #[error("opening the database: {0}")]
    Open(#[from] m6_core::sqlite::SqliteError),

    #[error("password hashing error: {0}")]
    Bcrypt(#[from] bcrypt::BcryptError),
}

pub type Result<T> = std::result::Result<T, AuthError>;

/// One `users` row as the list and membership SELECTs return it: id, username,
/// roles, created_at, must_change_password. Named because five positional
/// columns in a bare tuple is where a column-order mistake hides.
type UserRow = (String, String, String, i64, bool);

impl AuthError {
    /// Whether SQLite refused the statement because a lock is held, which the
    /// caller can retry once the lock is gone.
    ///
    /// SQLite reports a lock as `SQLITE_BUSY` while it is waiting and as
    /// `SQLITE_LOCKED` when the statement conflicts with one on the same
    /// connection. Every other failure is not retryable.
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            AuthError::Db(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy
                    || e.code == rusqlite::ErrorCode::DatabaseLocked
        )
    }
}

// ── Schema ───────────────────────────────────────────────────────────────────

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS users (
    id         TEXT PRIMARY KEY,
    username   TEXT UNIQUE NOT NULL,
    password   TEXT NOT NULL,
    roles      TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    must_change_password INTEGER NOT NULL DEFAULT 0,
    sessions_valid_after INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS groups (
    id   TEXT PRIMARY KEY,
    name TEXT UNIQUE NOT NULL
);

CREATE TABLE IF NOT EXISTS memberships (
    user_id  TEXT NOT NULL REFERENCES users(id)  ON DELETE CASCADE,
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    PRIMARY KEY (user_id, group_id)
);

CREATE TABLE IF NOT EXISTS refresh_tokens (
    token_hash TEXT PRIMARY KEY,
    user_id    TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    expires_at INTEGER NOT NULL,
    used       INTEGER NOT NULL DEFAULT 0,
    rotated_at INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS api_tokens (
    id         TEXT PRIMARY KEY,
    user_id    TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS account_locks (
    user_id         TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    failures        INTEGER NOT NULL DEFAULT 0,
    locked_until    INTEGER NOT NULL DEFAULT 0,
    last_failure_at INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS passkeys (
    cred_id     TEXT PRIMARY KEY,
    user_id     TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    credential  TEXT NOT NULL,
    created_at  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS passkeys_user_id ON passkeys(user_id);

CREATE TABLE IF NOT EXISTS enrolment_codes (
    code_hash  TEXT PRIMARY KEY,
    user_id    TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    used_at    INTEGER
);
";

/// Bring a database created before a column was added up to the current
/// schema. `CREATE TABLE IF NOT EXISTS` does not add a column to an existing
/// table, so each added column is applied here, guarded by a check that it is
/// still absent.
fn migrate(conn: &Connection) -> Result<()> {
    let mut names = Vec::new();
    {
        let mut stmt = conn.prepare("PRAGMA table_info(users)")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        for name in rows {
            names.push(name?);
        }
    }
    if !names.iter().any(|n| n == "must_change_password") {
        conn.execute(
            "ALTER TABLE users ADD COLUMN must_change_password INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !names.iter().any(|n| n == "sessions_valid_after") {
        conn.execute(
            "ALTER TABLE users ADD COLUMN sessions_valid_after INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    let mut refresh_names = Vec::new();
    {
        let mut stmt = conn.prepare("PRAGMA table_info(refresh_tokens)")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        for name in rows {
            refresh_names.push(name?);
        }
    }
    if !refresh_names.iter().any(|n| n == "used") {
        conn.execute(
            "ALTER TABLE refresh_tokens ADD COLUMN used INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !refresh_names.iter().any(|n| n == "rotated_at") {
        conn.execute(
            "ALTER TABLE refresh_tokens ADD COLUMN rotated_at INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    let mut lock_names = Vec::new();
    {
        let mut stmt = conn.prepare("PRAGMA table_info(account_locks)")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        for name in rows {
            lock_names.push(name?);
        }
    }
    if !lock_names.iter().any(|n| n == "last_failure_at") {
        conn.execute(
            "ALTER TABLE account_locks ADD COLUMN last_failure_at INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    Ok(())
}

/// The cost production hashes at.
///
/// A test fixture that needs a user hashes it at bcrypt's lowest cost, 4, through
/// `user_create_with_cost` or `user_set_password_with_cost`, which only exist
/// under `cfg(test)` or the `testkit` feature. The production functions pass
/// this number, and `production_hashes_at_cost_twelve` hashes through
/// `user_create` and reads the cost out of the stored hash, so a call site
/// cannot lower the round count a deployed site uses.
const BCRYPT_COST: u32 = 12;

/// A fixed cost-12 bcrypt hash, verified on the missing-user path so a login
/// for a username that does not exist does the same work as one for a user
/// with the wrong password. Nothing is ever verified against it, so the
/// plaintext it came from is irrelevant.
const DUMMY_BCRYPT_HASH: &str = "$2b$12$zAhvXKspUKstZwuwfyLAN.7EmoU2t6AEgKCQyIQqVVKZBLX7lAT6.";

// Count of bcrypt verifications, for the test that both the wrong-password
// and the missing-user paths run exactly one. Thread-local so parallel tests
// do not share the count. Present only under `cfg(test)`.
#[cfg(test)]
std::thread_local! {
    static BCRYPT_VERIFIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Verify `password` against `hash`, counting the call under test so the two
/// login paths can be shown to do equal work.
fn verify_bcrypt(password: &str, hash: &str) -> Result<bool> {
    #[cfg(test)]
    BCRYPT_VERIFIES.with(|count| count.set(count.get() + 1));
    Ok(bcrypt::verify(password, hash)?)
}

// ── Db ───────────────────────────────────────────────────────────────────────

pub struct Db(Connection);

impl Db {
    /// Open a connection and apply the schema.
    ///
    /// The connection comes from `m6_core::sqlite`, in WAL mode with a five
    /// second busy timeout and foreign keys on. Every connection to one file
    /// uses WAL, so the journal mode is set there and nowhere else. Workers
    /// that open one new database at the same time are covered by the retry
    /// of the WAL switch in that opener. The opener refuses a read-only file
    /// with `AuthError::Open` and turns on `recursive_triggers`.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = m6_core::sqlite::OpenOptions::default()
            .journal(m6_core::sqlite::Journal::Wal)
            .open(path)?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(Db(conn))
    }

    /// Open an existing database for reading, without applying the schema.
    ///
    /// This is the check side's opener. It needs the users, groups and
    /// memberships rows and never writes one, so the process that answers
    /// `/check` cannot be the one that creates the schema or edits a role.
    /// [`Db::open`] owns both, on the login side.
    ///
    /// The file is opened by [`m6_core::sqlite::open_read_only`], which cannot
    /// create the file and refuses every write through the connection.
    /// [`Db::schema_present`] is the start check that the login side has
    /// already created the schema.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = m6_core::sqlite::open_read_only(path)?;
        Ok(Db(conn))
    }

    /// Check that the file carries the auth schema, without writing it.
    ///
    /// A reader does not apply the schema, so a check process on a file the
    /// login side has not initialized asks this before it binds. A missing
    /// table is `Err`, as a corrupt database is.
    pub fn schema_present(&self) -> Result<()> {
        match self
            .0
            .query_row("SELECT 1 FROM users LIMIT 1", [], |_| Ok(()))
        {
            Ok(()) | Err(rusqlite::Error::QueryReturnedNoRows) => Ok(()),
            Err(e) => Err(AuthError::Db(e)),
        }
    }

    /// Stop waiting for another connection's lock, so a statement that meets one
    /// fails with `SQLITE_BUSY` at once.
    ///
    /// A service in an event loop calls this after its start-time open and
    /// defers a request that gets the error, because a wait here would hold the
    /// loop and every request behind it. A one-shot tool keeps `Db::open`'s
    /// five-second wait.
    pub fn no_busy_wait(&self) -> Result<()> {
        self.0.busy_timeout(Duration::ZERO)?;
        Ok(())
    }

    /// Close the database, handing the `Connection` back on failure so the
    /// caller can retry with it. That is rusqlite's own signature for `close`,
    /// and it is the reason the error is large: it carries a whole connection.
    /// Boxed so that size sits on the failure path rather than in every
    /// `Result` this function returns.
    pub fn close(self) -> std::result::Result<(), Box<(Connection, rusqlite::Error)>> {
        self.0.close().map_err(Box::new)
    }

    // ── helpers ──────────────────────────────────────────────────────────────

    fn user_groups_by_id(&self, user_id: &str) -> Result<Vec<String>> {
        let mut stmt = self.0.prepare(
            "SELECT g.name FROM groups g
             JOIN memberships m ON m.group_id = g.id
             WHERE m.user_id = ?1",
        )?;
        let groups: std::result::Result<Vec<String>, rusqlite::Error> = stmt
            .query_map(params![user_id], |row| row.get(0))?
            .collect();
        Ok(groups?)
    }

    fn row_to_user(
        &self,
        id: String,
        username: String,
        roles_json: String,
        created_at: i64,
        must_change_password: bool,
    ) -> Result<User> {
        let roles: Vec<String> =
            serde_json::from_str(&roles_json).map_err(|e| AuthError::Roles(username.clone(), e))?;
        let groups = self.user_groups_by_id(&id)?;
        Ok(User {
            id,
            username,
            roles,
            groups,
            created_at,
            must_change_password,
        })
    }

    // ── User ops ─────────────────────────────────────────────────────────────

    pub fn user_create(&self, username: &str, password: &str, roles: &[&str]) -> Result<User> {
        self.user_create_at_cost(username, password, roles, BCRYPT_COST, false)
    }

    /// As [`Db::user_create`], but set the must-change-password flag so the
    /// user's next login has to change the password first.
    pub fn user_create_with_must_change(
        &self,
        username: &str,
        password: &str,
        roles: &[&str],
        must_change: bool,
    ) -> Result<User> {
        self.user_create_at_cost(username, password, roles, BCRYPT_COST, must_change)
    }

    /// As [`Db::user_create`], hashing at `cost`.
    ///
    /// The cost is a parameter so a test fixture can create users at bcrypt's
    /// lowest cost, 4, which an unoptimised build hashes in a fraction of the
    /// time. The production path passes `BCRYPT_COST`, and no site setting
    /// chooses the round count.
    ///
    /// Compiled only for this crate's tests or with the `testkit` feature,
    /// which the fixture crates enable from their dev-dependencies. A
    /// production build cannot call this with a cost below `BCRYPT_COST`
    /// (private, so named here in backticks).
    #[cfg(any(test, feature = "testkit"))]
    pub fn user_create_with_cost(
        &self,
        username: &str,
        password: &str,
        roles: &[&str],
        cost: u32,
    ) -> Result<User> {
        self.user_create_at_cost(username, password, roles, cost, false)
    }

    /// [`Db::user_create_with_cost`] with the must-change flag, for a test
    /// that drives the forced password change.
    #[cfg(any(test, feature = "testkit"))]
    pub fn user_create_with_cost_and_must_change(
        &self,
        username: &str,
        password: &str,
        roles: &[&str],
        cost: u32,
        must_change: bool,
    ) -> Result<User> {
        self.user_create_at_cost(username, password, roles, cost, must_change)
    }

    fn user_create_at_cost(
        &self,
        username: &str,
        password: &str,
        roles: &[&str],
        cost: u32,
        must_change: bool,
    ) -> Result<User> {
        // Check for duplicate username first to give a good error
        let exists: bool = self.0.query_row(
            "SELECT COUNT(*) FROM users WHERE username = ?1",
            params![username],
            |row| row.get::<_, i64>(0),
        )? > 0;
        if exists {
            return Err(AuthError::UserExists(username.to_string()));
        }

        let id = Uuid::new_v4().to_string();
        let hash = bcrypt::hash(password, cost)?;
        let roles_json = serde_json::to_string(&roles).expect("serialising roles cannot fail");
        let created_at = crate::jwt::now_secs();

        self.0.execute(
            "INSERT INTO users (id, username, password, roles, created_at, must_change_password) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, username, hash, roles_json, created_at, must_change as i64],
        )?;

        Ok(User {
            id,
            username: username.to_string(),
            roles: roles.iter().map(|s| s.to_string()).collect(),
            groups: vec![],
            created_at,
            must_change_password: must_change,
        })
    }

    pub fn user_get(&self, username: &str) -> Result<Option<User>> {
        let result = self.0.query_row(
            "SELECT id, username, roles, created_at, must_change_password FROM users WHERE username = ?1",
            params![username],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, bool>(4)?,
                ))
            },
        );

        match result {
            Ok((id, uname, roles_json, created_at, must_change)) => Ok(Some(self.row_to_user(
                id,
                uname,
                roles_json,
                created_at,
                must_change,
            )?)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(AuthError::Db(e)),
        }
    }

    pub fn user_get_by_id(&self, id: &str) -> Result<Option<User>> {
        let result = self.0.query_row(
            "SELECT id, username, roles, created_at, must_change_password FROM users WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, bool>(4)?,
                ))
            },
        );

        match result {
            Ok((id, uname, roles_json, created_at, must_change)) => Ok(Some(self.row_to_user(
                id,
                uname,
                roles_json,
                created_at,
                must_change,
            )?)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(AuthError::Db(e)),
        }
    }

    pub fn user_list(&self) -> Result<Vec<User>> {
        let mut stmt = self
            .0
            .prepare("SELECT id, username, roles, created_at, must_change_password FROM users ORDER BY username")?;
        let rows: std::result::Result<Vec<UserRow>, rusqlite::Error> = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, bool>(4)?,
                ))
            })?
            .collect();

        let mut users = Vec::new();
        for (id, uname, roles_json, created_at, must_change) in rows? {
            users.push(self.row_to_user(id, uname, roles_json, created_at, must_change)?);
        }
        Ok(users)
    }

    /// Whether a user with this username exists, without loading their roles
    /// or groups. The login failure log uses this to say `known_user` without
    /// changing the answer, which stays the same for a wrong password and a
    /// missing user.
    pub fn user_exists(&self, username: &str) -> Result<bool> {
        let exists: bool = self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM users WHERE username = ?1)",
            params![username],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    /// The Unix time every session token minted before it is refused at
    /// `/check`. A logout, a password change and `sessions revoke-all` bump it,
    /// which is what lets a stolen session cookie be ended without rotating
    /// the signing key.
    pub fn user_sessions_valid_after(&self, user_id: &str) -> Result<i64> {
        let value: i64 = self.0.query_row(
            "SELECT sessions_valid_after FROM users WHERE id = ?1",
            params![user_id],
            |row| row.get(0),
        )?;
        Ok(value)
    }

    /// End every session token minted before now for one user, by moving
    /// `sessions_valid_after` to the current time. The refresh tokens of that
    /// user are not touched here: each caller decides whether they go too.
    pub fn sessions_revoke_for_user(&self, user_id: &str) -> Result<()> {
        let now = crate::jwt::now_secs();
        self.0.execute(
            "UPDATE users SET sessions_valid_after = ?1 WHERE id = ?2",
            params![now, user_id],
        )?;
        Ok(())
    }

    pub fn user_delete(&self, username: &str) -> Result<()> {
        let n = self
            .0
            .execute("DELETE FROM users WHERE username = ?1", params![username])?;
        if n == 0 {
            return Err(AuthError::UserNotFound(username.to_string()));
        }
        Ok(())
    }

    pub fn user_set_password(&self, username: &str, password: &str) -> Result<()> {
        self.user_set_password_at_cost(username, password, BCRYPT_COST)
    }

    /// As [`Db::user_set_password`], hashing at `cost`.
    ///
    /// The production path passes `BCRYPT_COST`. A test fixture passes 4, and
    /// this is compiled only for this crate's tests or with the `testkit`
    /// feature the fixture crates enable from their dev-dependencies.
    #[cfg(any(test, feature = "testkit"))]
    pub fn user_set_password_with_cost(
        &self,
        username: &str,
        password: &str,
        cost: u32,
    ) -> Result<()> {
        self.user_set_password_at_cost(username, password, cost)
    }

    fn user_set_password_at_cost(&self, username: &str, password: &str, cost: u32) -> Result<()> {
        let hash = bcrypt::hash(password, cost)?;
        // A password change also ends the must-change state, whatever path
        // set it: the operator's `user passwd`, or the user's own change.
        let n = self.0.execute(
            "UPDATE users SET password = ?1, must_change_password = 0 WHERE username = ?2",
            params![hash, username],
        )?;
        if n == 0 {
            return Err(AuthError::UserNotFound(username.to_string()));
        }
        Ok(())
    }

    /// Clear the account's password, making it a passwordless account, for a
    /// fixture that drives the passkey-assertion second factor. Only the
    /// fixture crates see this, so a production build cannot make an account
    /// passwordless.
    #[cfg(any(test, feature = "testkit"))]
    pub fn user_clear_password(&self, username: &str) -> Result<()> {
        let n = self.0.execute(
            "UPDATE users SET password = '' WHERE username = ?1",
            params![username],
        )?;
        if n == 0 {
            return Err(AuthError::UserNotFound(username.to_string()));
        }
        Ok(())
    }

    pub fn user_set_roles(&self, username: &str, roles: &[&str]) -> Result<()> {
        let roles_json = serde_json::to_string(&roles).expect("serialising roles cannot fail");
        let n = self.0.execute(
            "UPDATE users SET roles = ?1 WHERE username = ?2",
            params![roles_json, username],
        )?;
        if n == 0 {
            return Err(AuthError::UserNotFound(username.to_string()));
        }
        Ok(())
    }

    /// Returns `None` for wrong password OR non-existent user (no user enumeration).
    pub fn user_verify_password(&self, username: &str, password: &str) -> Result<Option<User>> {
        let result = self.0.query_row(
            "SELECT id, username, password, roles, created_at, must_change_password FROM users WHERE username = ?1",
            params![username],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, bool>(5)?,
                ))
            },
        );

        match result {
            Ok((id, uname, hash, roles_json, created_at, must_change)) => {
                // Read the whole user, groups included, before the expensive
                // verify. The verify is then the last step, so a database read
                // that fails busy leaves no password verified behind it.
                let user = self.row_to_user(id, uname, roles_json, created_at, must_change)?;
                if verify_bcrypt(password, &hash)? {
                    Ok(Some(user))
                } else {
                    Ok(None)
                }
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                // Run a verify against a fixed hash so a missing user costs the
                // same as a user with the wrong password, and the response time
                // does not reveal which usernames exist.
                let _ = verify_bcrypt(password, DUMMY_BCRYPT_HASH)?;
                Ok(None)
            }
            Err(e) => Err(AuthError::Db(e)),
        }
    }

    /// Whether the account stores a password. A passwordless account stores an
    /// empty hash; every account stores one until a future release adds such
    /// accounts. The passkey write routes use this to choose the second factor:
    /// the current password for an account that has one, else an assertion from
    /// an already-registered passkey.
    pub fn user_has_password(&self, username: &str) -> Result<bool> {
        let hash: String = self.0.query_row(
            "SELECT password FROM users WHERE username = ?1",
            params![username],
            |row| row.get(0),
        )?;
        Ok(!hash.is_empty())
    }

    // ── Group ops ────────────────────────────────────────────────────────────

    pub fn group_create(&self, name: &str) -> Result<Group> {
        let exists: bool = self.0.query_row(
            "SELECT COUNT(*) FROM groups WHERE name = ?1",
            params![name],
            |row| row.get::<_, i64>(0),
        )? > 0;
        if exists {
            return Err(AuthError::GroupExists(name.to_string()));
        }

        let id = Uuid::new_v4().to_string();
        self.0.execute(
            "INSERT INTO groups (id, name) VALUES (?1, ?2)",
            params![id, name],
        )?;
        Ok(Group {
            id,
            name: name.to_string(),
            members: vec![],
        })
    }

    pub fn group_get(&self, name: &str) -> Result<Option<Group>> {
        let result = self.0.query_row(
            "SELECT id, name FROM groups WHERE name = ?1",
            params![name],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        );

        match result {
            Ok((id, gname)) => {
                let members = self.group_member_names_by_id(&id)?;
                Ok(Some(Group {
                    id,
                    name: gname,
                    members,
                }))
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(AuthError::Db(e)),
        }
    }

    pub fn group_list(&self) -> Result<Vec<Group>> {
        let mut stmt = self
            .0
            .prepare("SELECT id, name FROM groups ORDER BY name")?;
        let rows: std::result::Result<Vec<(String, String)>, rusqlite::Error> = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect();

        let mut groups = Vec::new();
        for (id, name) in rows? {
            let members = self.group_member_names_by_id(&id)?;
            groups.push(Group { id, name, members });
        }
        Ok(groups)
    }

    pub fn group_delete(&self, name: &str) -> Result<()> {
        let n = self
            .0
            .execute("DELETE FROM groups WHERE name = ?1", params![name])?;
        if n == 0 {
            return Err(AuthError::GroupNotFound(name.to_string()));
        }
        Ok(())
    }

    pub fn group_member_add(&self, group: &str, username: &str) -> Result<()> {
        // Resolve group id
        let group_id = self.group_id_by_name(group)?;
        let user_id = self.user_id_by_name(username)?;

        self.0.execute(
            "INSERT OR IGNORE INTO memberships (user_id, group_id) VALUES (?1, ?2)",
            params![user_id, group_id],
        )?;
        Ok(())
    }

    pub fn group_member_remove(&self, group: &str, username: &str) -> Result<()> {
        let group_id = self.group_id_by_name(group)?;
        let user_id = self.user_id_by_name(username)?;

        self.0.execute(
            "DELETE FROM memberships WHERE user_id = ?1 AND group_id = ?2",
            params![user_id, group_id],
        )?;
        Ok(())
    }

    pub fn group_members(&self, group: &str) -> Result<Vec<User>> {
        let group_id = self.group_id_by_name(group)?;

        let mut stmt = self.0.prepare(
            "SELECT u.id, u.username, u.roles, u.created_at, u.must_change_password
             FROM users u
             JOIN memberships m ON m.user_id = u.id
             WHERE m.group_id = ?1
             ORDER BY u.username",
        )?;
        let rows: std::result::Result<Vec<UserRow>, rusqlite::Error> = stmt
            .query_map(params![group_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, bool>(4)?,
                ))
            })?
            .collect();

        let mut users = Vec::new();
        for (id, uname, roles_json, created_at, must_change) in rows? {
            users.push(self.row_to_user(id, uname, roles_json, created_at, must_change)?);
        }
        Ok(users)
    }

    pub fn user_groups(&self, username: &str) -> Result<Vec<String>> {
        let user_id = self.user_id_by_name(username)?;
        self.user_groups_by_id(&user_id)
    }

    // ── Refresh token ops ────────────────────────────────────────────────────

    pub fn refresh_token_store(
        &self,
        user_id: &str,
        token_hash: &str,
        expires_at: i64,
    ) -> Result<()> {
        self.0.execute(
            "INSERT OR REPLACE INTO refresh_tokens (token_hash, user_id, expires_at) VALUES (?1, ?2, ?3)",
            params![token_hash, user_id, expires_at],
        )?;
        Ok(())
    }

    /// Returns the user_id if the token exists and has not expired.
    pub fn refresh_token_verify(&self, token_hash: &str) -> Result<Option<String>> {
        let now = crate::jwt::now_secs();

        let result = self.0.query_row(
            "SELECT user_id FROM refresh_tokens WHERE token_hash = ?1 AND expires_at > ?2",
            params![token_hash, now],
            |row| row.get::<_, String>(0),
        );

        match result {
            Ok(user_id) => Ok(Some(user_id)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(AuthError::Db(e)),
        }
    }

    /// The user a refresh token names, whether it was already used and when it
    /// was rotated, for a token that still exists and has not expired. `None`
    /// for a token that does not exist or has expired.
    pub fn refresh_token_get(&self, token_hash: &str) -> Result<Option<(String, bool, i64)>> {
        let now = crate::jwt::now_secs();

        let result = self.0.query_row(
            "SELECT user_id, used, rotated_at FROM refresh_tokens WHERE token_hash = ?1 AND expires_at > ?2",
            params![token_hash, now],
            |row| Ok((
                row.get::<_, String>(0)?,
                row.get::<_, bool>(1)?,
                row.get::<_, i64>(2)?,
            )),
        );

        match result {
            Ok(row) => Ok(Some(row)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(AuthError::Db(e)),
        }
    }

    /// Rotate a refresh token: mark the presented one used, record when it was
    /// rotated and store its replacement. One transaction, so a reuse racing a
    /// rotation cannot see a half-written pair.
    pub fn refresh_token_rotate(
        &self,
        old_hash: &str,
        new_hash: &str,
        user_id: &str,
        expires_at: i64,
    ) -> Result<()> {
        let now = crate::jwt::now_secs();
        let tx = self.0.unchecked_transaction()?;
        tx.execute(
            "UPDATE refresh_tokens SET used = 1, rotated_at = ?2 WHERE token_hash = ?1",
            params![old_hash, now],
        )?;
        tx.execute(
            "INSERT INTO refresh_tokens (token_hash, user_id, expires_at, used)
             VALUES (?1, ?2, ?3, 0)",
            params![new_hash, user_id, expires_at],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn refresh_token_revoke(&self, token_hash: &str) -> Result<()> {
        self.0.execute(
            "DELETE FROM refresh_tokens WHERE token_hash = ?1",
            params![token_hash],
        )?;
        Ok(())
    }

    pub fn refresh_tokens_revoke_all(&self, user_id: &str) -> Result<()> {
        self.0.execute(
            "DELETE FROM refresh_tokens WHERE user_id = ?1",
            params![user_id],
        )?;
        Ok(())
    }

    /// Delete every refresh-token row and end every session token minted so
    /// far, the `sessions revoke-all` gesture.
    ///
    /// A session token is refused at `/check` when its `iat` is older than the
    /// user's `sessions_valid_after`, so moving that timestamp forward for
    /// every user is what ends the access tokens; deleting the refresh rows is
    /// what stops new ones being minted. One transaction, and the number of
    /// refresh rows removed is returned.
    pub fn sessions_revoke_all(&self) -> Result<usize> {
        let now = crate::jwt::now_secs();
        let tx = self.0.unchecked_transaction()?;
        tx.execute("UPDATE users SET sessions_valid_after = ?1", params![now])?;
        let deleted = tx.execute("DELETE FROM refresh_tokens", [])?;
        tx.commit()?;
        Ok(deleted)
    }

    // ── API token ops ────────────────────────────────────────────────────────

    pub fn api_token_create(
        &self,
        user_id: &str,
        username: &str,
        name: &str,
        token_hash: &str,
        expires_at: i64,
    ) -> Result<ApiToken> {
        let id = Uuid::new_v4().to_string();
        let created_at = crate::jwt::now_secs();
        self.0.execute(
            "INSERT INTO api_tokens (id, user_id, name, token_hash, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, user_id, name, token_hash, created_at, expires_at],
        )?;
        Ok(ApiToken {
            id,
            user_id: user_id.to_string(),
            username: username.to_string(),
            name: name.to_string(),
            created_at,
            expires_at,
        })
    }

    pub fn api_token_list(&self, username: &str) -> Result<Vec<ApiToken>> {
        let user_id = self.user_id_by_name(username)?;
        let mut stmt = self.0.prepare(
            "SELECT id, user_id, name, created_at, expires_at
             FROM api_tokens WHERE user_id = ?1 ORDER BY created_at DESC",
        )?;
        /// One `api_tokens` row as the query returns it: id, user_id, name,
        /// created_at, expires_at. Named because five positional columns in a
        /// bare tuple is exactly where a column order mistake hides.
        type TokenRow = (String, String, String, i64, i64);
        let rows: std::result::Result<Vec<TokenRow>, rusqlite::Error> = stmt
            .query_map(params![user_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?
            .collect();
        Ok(rows?
            .into_iter()
            .map(|(id, uid, name, ca, ea)| ApiToken {
                id,
                user_id: uid,
                username: username.to_string(),
                name,
                created_at: ca,
                expires_at: ea,
            })
            .collect())
    }

    pub fn api_token_revoke(&self, token_id: &str) -> Result<()> {
        let n = self
            .0
            .execute("DELETE FROM api_tokens WHERE id = ?1", params![token_id])?;
        if n == 0 {
            return Err(AuthError::ApiTokenNotFound(token_id.to_string()));
        }
        Ok(())
    }

    /// Returns the user_id when `token_hash` names a live API token: a row
    /// whose expiry is still in the future. A revoked token has no row, so
    /// revoking an API token ends it at the next check, the same shape
    /// [`refresh_token_verify`](Self::refresh_token_verify) gives a refresh
    /// token.
    pub fn api_token_verify(&self, token_hash: &str) -> Result<Option<String>> {
        let now = crate::jwt::now_secs();

        let result = self.0.query_row(
            "SELECT user_id FROM api_tokens WHERE token_hash = ?1 AND expires_at > ?2",
            params![token_hash, now],
            |row| row.get::<_, String>(0),
        );

        match result {
            Ok(user_id) => Ok(Some(user_id)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(AuthError::Db(e)),
        }
    }

    // ── Account lock ops ────────────────────────────────────────────────────

    /// One account's lock state, keyed by username. A username with no row is
    /// not locked and carries no failures.
    pub fn account_lock_status(&self, username: &str) -> Result<AccountLock> {
        let result = self.0.query_row(
            "SELECT a.failures, a.locked_until, a.last_failure_at FROM account_locks a
             JOIN users u ON u.id = a.user_id WHERE u.username = ?1",
            params![username],
            |row| {
                Ok(AccountLock {
                    failures: row.get::<_, u32>(0)?,
                    locked_until: row.get::<_, i64>(1)?,
                    last_failure_at: row.get::<_, i64>(2)?,
                })
            },
        );
        match result {
            Ok(lock) => Ok(lock),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(AccountLock {
                failures: 0,
                locked_until: 0,
                last_failure_at: 0,
            }),
            Err(e) => Err(AuthError::Db(e)),
        }
    }

    /// Record one failed password and return the account's new lock state.
    ///
    /// The delay doubles per consecutive failure from `initial_secs`, capped at
    /// `max_secs`. A failure is consecutive when it arrives within
    /// `max_secs` of the previous failure, so a caller that waits out each
    /// growing lock still climbs, while a trickle slower than the whole cap
    /// window restarts at one. A username with no user row is not recorded, so
    /// a missing username never gains a lock row.
    pub fn account_lock_record_failure(
        &self,
        username: &str,
        initial_secs: u64,
        max_secs: u64,
    ) -> Result<AccountLock> {
        let now = crate::jwt::now_secs();
        let current = self.account_lock_status(username)?;
        let failures = if current.last_failure_at > 0
            && now.saturating_sub(current.last_failure_at) <= max_secs as i64
        {
            current.failures.saturating_add(1)
        } else {
            1
        };
        let delay = progressive_delay(initial_secs, max_secs, failures);
        let locked_until = now + delay as i64;
        self.0.execute(
            "INSERT INTO account_locks (user_id, failures, locked_until, last_failure_at)
             SELECT id, ?2, ?3, ?4 FROM users WHERE username = ?1
             ON CONFLICT(user_id) DO UPDATE SET failures = ?2, locked_until = ?3, last_failure_at = ?4",
            params![username, failures as i64, locked_until, now],
        )?;
        self.account_lock_status(username)
    }

    /// Clear the account's failure count and lock after a correct password.
    pub fn account_lock_clear(&self, username: &str) -> Result<()> {
        self.0.execute(
            "DELETE FROM account_locks WHERE user_id = (SELECT id FROM users WHERE username = ?1)",
            params![username],
        )?;
        Ok(())
    }

    /// Unlock an account and reset its failure count, the `user unlock` gesture.
    pub fn account_lock_unlock(&self, username: &str) -> Result<()> {
        self.account_lock_clear(username)
    }

    /// Set an account's lock end directly, so a test can walk a lock's expiry
    /// without sleeping. Testkit only.
    /// Set an account's lock end and its previous-failure time directly, so a
    /// test can walk a lock's expiry and the cap window without sleeping. The
    /// failure count is preserved, so a test that only wants the time to move
    /// keeps the series it built. Testkit only.
    #[cfg(any(test, feature = "testkit"))]
    pub fn account_lock_set_locked_until(&self, username: &str, locked_until: i64) -> Result<()> {
        self.0.execute(
            "INSERT INTO account_locks (user_id, failures, locked_until, last_failure_at)
             SELECT id, 0, ?2, ?2 FROM users WHERE username = ?1
             ON CONFLICT(user_id) DO UPDATE SET locked_until = ?2, last_failure_at = ?2",
            params![username, locked_until],
        )?;
        Ok(())
    }

    // ── Passkey ops ───────────────────────────────────────────────────────────

    /// Store one passkey against an account. The `credential` field is the
    /// serialised WebAuthn `Passkey`, and the caller serialises and deserialises
    /// it through [`crate::webauthn`], so the storage layer never reads the
    /// public key or the counter it holds.
    pub fn passkey_store(
        &self,
        cred_id: &str,
        user_id: &str,
        name: &str,
        credential: &str,
    ) -> Result<()> {
        let created_at = crate::jwt::now_secs();
        self.0.execute(
            "INSERT INTO passkeys (cred_id, user_id, name, credential, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![cred_id, user_id, name, credential, created_at],
        )?;
        Ok(())
    }

    /// Whether any account already holds this credential id. The finish route
    /// refuses a second registration of the same id, as the WebAuthn
    /// specification requires.
    pub fn passkey_cred_id_exists(&self, cred_id: &str) -> Result<bool> {
        let exists: bool = self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM passkeys WHERE cred_id = ?1)",
            params![cred_id],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    /// One account's passkeys, newest first.
    pub fn passkey_list(&self, user_id: &str) -> Result<Vec<PasskeyRecord>> {
        let mut stmt = self.0.prepare(
            "SELECT cred_id, name, credential, created_at FROM passkeys
             WHERE user_id = ?1 ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![user_id], |row| {
            Ok(PasskeyRecord {
                cred_id: row.get(0)?,
                name: row.get(1)?,
                credential: row.get(2)?,
                created_at: row.get(3)?,
            })
        })?;
        let records: std::result::Result<Vec<PasskeyRecord>, rusqlite::Error> = rows.collect();
        Ok(records?)
    }

    /// Replace the serialised `Passkey` for one credential id, after an
    /// authentication advanced the counter or the backup state.
    pub fn passkey_update_credential(&self, cred_id: &str, credential: &str) -> Result<()> {
        let n = self.0.execute(
            "UPDATE passkeys SET credential = ?2 WHERE cred_id = ?1",
            params![cred_id, credential],
        )?;
        if n == 0 {
            return Err(AuthError::PasskeyNotFound(cred_id.to_string()));
        }
        Ok(())
    }

    /// Remove one passkey, returning whether a row was removed.
    pub fn passkey_delete(&self, cred_id: &str) -> Result<bool> {
        let n = self
            .0
            .execute("DELETE FROM passkeys WHERE cred_id = ?1", params![cred_id])?;
        Ok(n > 0)
    }

    // ── Enrolment code ops ───────────────────────────────────────────────────

    /// Store an enrolment code's hash for one account, expiring at `expires_at`.
    pub fn enrolment_code_issue(
        &self,
        user_id: &str,
        code_hash: &str,
        expires_at: i64,
    ) -> Result<()> {
        let created_at = crate::jwt::now_secs();
        self.0.execute(
            "INSERT INTO enrolment_codes (code_hash, user_id, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![code_hash, user_id, created_at, expires_at],
        )?;
        Ok(())
    }

    /// Redeem an enrolment code: mark it used and return the account it names.
    ///
    /// One `UPDATE ... RETURNING` statement, so the check for an unused and
    /// unexpired row and the mark are one step, and a second redemption of the
    /// same code finds no row and returns `None`. An expired or absent code
    /// returns `None` the same way, so the two are not told apart.
    pub fn enrolment_code_redeem(&self, code_hash: &str) -> Result<Option<String>> {
        let now = crate::jwt::now_secs();
        let result = self.0.query_row(
            "UPDATE enrolment_codes SET used_at = ?1
             WHERE code_hash = ?2 AND used_at IS NULL AND expires_at > ?1
             RETURNING user_id",
            params![now, code_hash],
            |row| row.get::<_, String>(0),
        );
        match result {
            Ok(user_id) => Ok(Some(user_id)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(AuthError::Db(e)),
        }
    }

    // ── Private helpers ──────────────────────────────────────────────────────

    fn group_id_by_name(&self, name: &str) -> Result<String> {
        let result = self.0.query_row(
            "SELECT id FROM groups WHERE name = ?1",
            params![name],
            |row| row.get::<_, String>(0),
        );
        match result {
            Ok(id) => Ok(id),
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                Err(AuthError::GroupNotFound(name.to_string()))
            }
            Err(e) => Err(AuthError::Db(e)),
        }
    }

    fn user_id_by_name(&self, username: &str) -> Result<String> {
        let result = self.0.query_row(
            "SELECT id FROM users WHERE username = ?1",
            params![username],
            |row| row.get::<_, String>(0),
        );
        match result {
            Ok(id) => Ok(id),
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                Err(AuthError::UserNotFound(username.to_string()))
            }
            Err(e) => Err(AuthError::Db(e)),
        }
    }

    fn group_member_names_by_id(&self, group_id: &str) -> Result<Vec<String>> {
        let mut stmt = self.0.prepare(
            "SELECT u.username FROM users u
             JOIN memberships m ON m.user_id = u.id
             WHERE m.group_id = ?1
             ORDER BY u.username",
        )?;
        let names: std::result::Result<Vec<String>, rusqlite::Error> = stmt
            .query_map(params![group_id], |row| row.get(0))?
            .collect();
        Ok(names?)
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    fn tmp_db() -> (Db, NamedTempFile) {
        let f = NamedTempFile::new().expect("tempfile");
        let db = Db::open(f.path()).expect("open db");
        (db, f)
    }

    /// The cost a unit test hashes at: bcrypt's lowest, 4.
    ///
    /// Production passes `BCRYPT_COST`, and the test below reads that number.
    const TEST_BCRYPT_COST: u32 = 4;

    /// Create a user at [`TEST_BCRYPT_COST`]. The production `user_create` is
    /// the same code with `BCRYPT_COST` passed in.
    trait TestUser {
        fn user_create_test(&self, username: &str, password: &str, roles: &[&str]) -> Result<User>;
        fn user_set_password_test(&self, username: &str, password: &str) -> Result<()>;
    }

    impl TestUser for Db {
        fn user_create_test(&self, username: &str, password: &str, roles: &[&str]) -> Result<User> {
            self.user_create_with_cost(username, password, roles, TEST_BCRYPT_COST)
        }

        fn user_set_password_test(&self, username: &str, password: &str) -> Result<()> {
            self.user_set_password_with_cost(username, password, TEST_BCRYPT_COST)
        }
    }

    // ── The hash cost ────────────────────────────────────────────────────────

    /// Production hashes at cost 12 even though these tests hash at 4.
    ///
    /// Reading `BCRYPT_COST` alone would not catch a call site that passed
    /// some other number to `user_create`. This hashes through `user_create`
    /// and reads the cost back out of the stored bcrypt hash, so lowering the
    /// round count anywhere on the production path fails it.
    #[test]
    fn production_hashes_at_cost_twelve() {
        let (db, _f) = tmp_db();
        db.user_create("cost-check", "hunter2", &["user"])
            .expect("create a user at production's cost");
        let hash: String =
            db.0.query_row(
                "SELECT password FROM users WHERE username = ?1",
                ["cost-check"],
                |row| row.get(0),
            )
            .expect("the stored hash");
        // bcrypt's modular crypt format: $2b$<cost>$<salt><hash>.
        let cost: u32 = hash
            .split('$')
            .nth(2)
            .and_then(|field| field.parse().ok())
            .unwrap_or_else(|| panic!("not a bcrypt hash: {hash}"));
        assert_eq!(
            cost, 12,
            "user_create hashed at cost {cost}, so every stored password is weaker than production requires"
        );
        assert!(
            TEST_BCRYPT_COST < cost,
            "the test cost {TEST_BCRYPT_COST} is not cheaper than production's {cost}"
        );
    }

    // ── WAL mode ─────────────────────────────────────────────────────────────

    #[test]
    fn test_wal_mode() {
        let (db, _f) = tmp_db();
        let mode: String =
            db.0.query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .expect("pragma");
        assert_eq!(mode, "wal");
    }

    // ── Read-only open ───────────────────────────────────────────────────────

    /// The reader beside a writer reads the rows the writer committed.
    #[test]
    fn an_open_for_reading_reads_the_writers_rows() {
        let (writer, f) = tmp_db();
        writer
            .user_create_test("alice", "pass", &["admin"])
            .expect("create");
        let reader = Db::open_read_only(f.path()).expect("open for reading");
        reader.schema_present().expect("the schema is present");
        let got = reader
            .user_get("alice")
            .expect("get")
            .expect("alice exists");
        assert_eq!(got.roles, vec!["admin".to_string()]);
    }

    /// A write through the reader fails with `SQLITE_READONLY`. This is the
    /// check side's guarantee: the process that parses a client token on every
    /// protected request cannot edit a role.
    #[test]
    fn an_open_for_reading_refuses_a_write() {
        let (writer, f) = tmp_db();
        writer
            .user_create_test("alice", "pass", &[])
            .expect("create");
        let reader = Db::open_read_only(f.path()).expect("open for reading");
        let err = reader
            .user_create_test("bob", "pass", &[])
            .expect_err("a write through a reader must fail");
        assert!(
            matches!(
                err,
                AuthError::Db(rusqlite::Error::SqliteFailure(ref e, _))
                    if e.code == rusqlite::ErrorCode::ReadOnly
            ),
            "expected SQLITE_READONLY, got {err}"
        );
    }

    /// A reader never creates the file, so a check process on a missing
    /// database stops at start and leaves no file behind.
    #[test]
    fn an_open_for_reading_does_not_create_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("absent.db");
        assert!(Db::open_read_only(&path).is_err());
        assert!(!path.exists(), "the reader created {}", path.display());
    }

    /// A file with no auth schema is not present, and asking is not a write.
    #[test]
    fn schema_present_is_false_without_the_schema() {
        let f = NamedTempFile::new().expect("tempfile");
        let reader = Db::open_read_only(f.path()).expect("open for reading");
        assert!(
            reader.schema_present().is_err(),
            "an empty file has no users table"
        );
    }

    // ── User create / get ─────────────────────────────────────────────────────

    #[test]
    fn test_user_create_and_get() {
        let (db, _f) = tmp_db();
        let u = db
            .user_create_test("alice", "hunter2", &["admin", "user"])
            .expect("create");
        assert_eq!(u.username, "alice");
        assert!(u.roles.contains(&"admin".to_string()));
        assert!(u.roles.contains(&"user".to_string()));

        let got = db.user_get("alice").expect("get").expect("some");
        assert_eq!(got.id, u.id);
        assert_eq!(got.username, "alice");
    }

    /// A username can be an email address: the `@`, `.`, `+` and `-`
    /// characters are ordinary, so `matthew@example.com` creates and logs in.
    #[test]
    fn test_email_address_usernames_create_and_verify() {
        let (db, _f) = tmp_db();
        for name in [
            "matthew@example.com",
            "first.last+tag@example.co.uk",
            "user-name@example.com",
        ] {
            db.user_create_test(name, "hunter2", &[])
                .unwrap_or_else(|e| panic!("create {name}: {e}"));
            assert_eq!(
                db.user_get(name).expect("get").expect("some").username,
                name,
                "the username must round-trip"
            );
            assert!(
                db.user_verify_password(name, "hunter2")
                    .expect("verify")
                    .is_some(),
                "an email-address username must be able to log in"
            );
        }
    }

    #[test]
    fn test_user_create_duplicate() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "pass1", &[])
            .expect("first create");
        let err = db
            .user_create_test("alice", "pass2", &[])
            .expect_err("should fail");
        assert!(matches!(err, AuthError::UserExists(_)));
    }

    #[test]
    fn test_user_get_nonexistent() {
        let (db, _f) = tmp_db();
        let r = db.user_get("nobody").expect("query ok");
        assert!(r.is_none());
    }

    #[test]
    fn test_user_get_by_id() {
        let (db, _f) = tmp_db();
        let u = db
            .user_create_test("bob", "pass", &["user"])
            .expect("create");
        let got = db.user_get_by_id(&u.id).expect("get").expect("some");
        assert_eq!(got.username, "bob");
    }

    #[test]
    fn test_user_list() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "p1", &[]).expect("c1");
        db.user_create_test("bob", "p2", &[]).expect("c2");
        let list = db.user_list().expect("list");
        assert_eq!(list.len(), 2);
        assert!(list.iter().any(|u| u.username == "alice"));
        assert!(list.iter().any(|u| u.username == "bob"));
    }

    #[test]
    fn test_corrupted_roles_is_an_error() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "pass", &["admin"])
            .expect("create");
        db.0.execute(
            "UPDATE users SET roles = 'not-json' WHERE username = 'alice'",
            [],
        )
        .expect("corrupt roles");
        let err = db.user_get("alice").expect_err("should fail");
        assert!(matches!(err, AuthError::Roles(..)));
    }

    // ── user_delete cascade ───────────────────────────────────────────────────

    #[test]
    fn test_user_delete_cascades() {
        let (db, _f) = tmp_db();
        let u = db.user_create_test("alice", "pass", &[]).expect("create");
        let _g = db.group_create("admins").expect("group");
        db.group_member_add("admins", "alice").expect("add member");
        db.refresh_token_store(&u.id, "tok_hash_1", i64::MAX)
            .expect("store token");

        // Confirm membership and token exist
        let members = db.group_members("admins").expect("members");
        assert_eq!(members.len(), 1);

        db.user_delete("alice").expect("delete");

        // Group still exists
        let g = db.group_get("admins").expect("get").expect("some");
        assert_eq!(g.members.len(), 0);

        // Token gone — refresh_token_verify should return None
        let tv = db.refresh_token_verify("tok_hash_1").expect("verify");
        assert!(tv.is_none());
    }

    #[test]
    fn test_user_delete_not_found() {
        let (db, _f) = tmp_db();
        let err = db.user_delete("ghost").expect_err("should fail");
        assert!(matches!(err, AuthError::UserNotFound(_)));
    }

    // ── user_set_password / user_set_roles ────────────────────────────────────

    #[test]
    fn test_user_set_password() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "old_pass", &[])
            .expect("create");
        db.user_set_password_test("alice", "new_pass")
            .expect("set pw");

        assert!(db
            .user_verify_password("alice", "old_pass")
            .expect("verify")
            .is_none());
        assert!(db
            .user_verify_password("alice", "new_pass")
            .expect("verify")
            .is_some());
    }

    /// The must-change flag is stored on create and cleared by a password
    /// change, whichever path changed it.
    #[test]
    fn test_must_change_password_flag() {
        let (db, _f) = tmp_db();
        let alice = db.user_create_test("alice", "first", &[]).expect("create");
        assert!(
            !alice.must_change_password,
            "a normal create must not set the flag"
        );

        let bob = db
            .user_create_with_cost_and_must_change("bob", "first", &[], 4, true)
            .expect("create bob");
        assert!(bob.must_change_password, "the flag must be set on create");
        assert!(
            db.user_get("bob")
                .expect("get")
                .expect("some")
                .must_change_password,
            "the flag must read back from the row"
        );

        // A password change clears it.
        db.user_set_password_test("bob", "second").expect("set pw");
        assert!(
            !db.user_get("bob")
                .expect("get")
                .expect("some")
                .must_change_password,
            "a password change must clear the flag"
        );
    }

    #[test]
    fn user_exists_reports_whether_the_row_is_there() {
        let (db, _f) = tmp_db();
        assert!(!db.user_exists("alice").expect("absent"), "not created yet");
        db.user_create_test("alice", "first", &[]).expect("create");
        assert!(db.user_exists("alice").expect("present"), "created");
        db.user_delete("alice").expect("delete");
        assert!(!db.user_exists("alice").expect("deleted"), "gone again");
    }

    /// A database created before the column existed gains it on open, so an
    /// operator upgrading a live database does not lose the flag.
    #[test]
    fn the_migration_adds_the_column_to_an_existing_users_table() {
        let f = NamedTempFile::new().expect("tempfile");
        // Create an old-shape users table by hand, then open through Db.
        let conn = rusqlite::Connection::open(f.path()).expect("open");
        conn.execute_batch(
            "CREATE TABLE users (
                id TEXT PRIMARY KEY,
                username TEXT UNIQUE NOT NULL,
                password TEXT NOT NULL,
                roles TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );",
        )
        .expect("old schema");
        drop(conn);

        let db = Db::open(f.path()).expect("open through Db");
        // The column is present and the flag reads false.
        db.user_create_test("alice", "pw", &[]).expect("create");
        assert!(
            !db.user_get("alice")
                .expect("get")
                .expect("some")
                .must_change_password,
            "the migrated column must default to false"
        );
    }

    #[test]
    fn test_user_set_roles() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "pass", &["user"])
            .expect("create");
        db.user_set_roles("alice", &["admin", "mod"])
            .expect("set roles");
        let u = db.user_get("alice").expect("get").expect("some");
        assert!(u.roles.contains(&"admin".to_string()));
        assert!(u.roles.contains(&"mod".to_string()));
        assert!(!u.roles.contains(&"user".to_string()));
    }

    // ── user_verify_password ─────────────────────────────────────────────────

    #[test]
    fn test_verify_correct_password() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "correct", &["user"])
            .expect("create");
        let u = db
            .user_verify_password("alice", "correct")
            .expect("verify")
            .expect("some");
        assert_eq!(u.username, "alice");
    }

    #[test]
    fn test_verify_wrong_password_returns_none() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "correct", &[])
            .expect("create");
        let r = db.user_verify_password("alice", "wrong").expect("verify");
        assert!(r.is_none());
    }

    #[test]
    fn test_verify_nonexistent_user_returns_none() {
        let (db, _f) = tmp_db();
        let r = db.user_verify_password("nobody", "pass").expect("verify");
        assert!(r.is_none());
    }

    #[test]
    fn test_verify_runs_one_bcrypt_verify_on_both_paths() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "correct", &[])
            .expect("create");

        BCRYPT_VERIFIES.with(|count| count.set(0));
        let wrong = db.user_verify_password("alice", "wrong").expect("verify");
        assert!(wrong.is_none());
        assert_eq!(BCRYPT_VERIFIES.with(|count| count.get()), 1);

        BCRYPT_VERIFIES.with(|count| count.set(0));
        let missing = db.user_verify_password("nobody", "wrong").expect("verify");
        assert!(missing.is_none());
        assert_eq!(BCRYPT_VERIFIES.with(|count| count.get()), 1);
    }

    // ── Group ops ─────────────────────────────────────────────────────────────

    #[test]
    fn test_group_create_and_get() {
        let (db, _f) = tmp_db();
        let g = db.group_create("editors").expect("create");
        assert_eq!(g.name, "editors");
        assert!(g.members.is_empty());

        let got = db.group_get("editors").expect("get").expect("some");
        assert_eq!(got.id, g.id);
    }

    #[test]
    fn test_group_create_duplicate() {
        let (db, _f) = tmp_db();
        db.group_create("editors").expect("first");
        let err = db.group_create("editors").expect_err("should fail");
        assert!(matches!(err, AuthError::GroupExists(_)));
    }

    #[test]
    fn test_group_get_nonexistent() {
        let (db, _f) = tmp_db();
        let r = db.group_get("missing").expect("query ok");
        assert!(r.is_none());
    }

    #[test]
    fn test_group_list() {
        let (db, _f) = tmp_db();
        db.group_create("a").expect("c1");
        db.group_create("b").expect("c2");
        let list = db.group_list().expect("list");
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn test_group_delete() {
        let (db, _f) = tmp_db();
        db.group_create("tmp").expect("create");
        db.group_delete("tmp").expect("delete");
        let r = db.group_get("tmp").expect("query");
        assert!(r.is_none());
    }

    #[test]
    fn test_group_delete_not_found() {
        let (db, _f) = tmp_db();
        let err = db.group_delete("ghost").expect_err("should fail");
        assert!(matches!(err, AuthError::GroupNotFound(_)));
    }

    // ── Membership ops ────────────────────────────────────────────────────────

    #[test]
    fn test_group_member_add_remove() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "p", &[]).expect("user");
        db.group_create("team").expect("group");
        db.group_member_add("team", "alice").expect("add");

        let members = db.group_members("team").expect("members");
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].username, "alice");

        let groups = db.user_groups("alice").expect("groups");
        assert!(groups.contains(&"team".to_string()));

        db.group_member_remove("team", "alice").expect("remove");
        let members = db.group_members("team").expect("after remove");
        assert!(members.is_empty());
    }

    #[test]
    fn test_group_member_add_idempotent() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "p", &[]).expect("user");
        db.group_create("team").expect("group");
        db.group_member_add("team", "alice").expect("first add");
        db.group_member_add("team", "alice")
            .expect("second add idempotent");
        let members = db.group_members("team").expect("members");
        assert_eq!(members.len(), 1);
    }

    #[test]
    fn test_group_member_add_unknown_group() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "p", &[]).expect("user");
        let err = db
            .group_member_add("nonexistent", "alice")
            .expect_err("should fail");
        assert!(matches!(err, AuthError::GroupNotFound(_)));
    }

    #[test]
    fn test_group_member_add_unknown_user() {
        let (db, _f) = tmp_db();
        db.group_create("team").expect("group");
        let err = db
            .group_member_add("team", "ghost")
            .expect_err("should fail");
        assert!(matches!(err, AuthError::UserNotFound(_)));
    }

    #[test]
    fn test_user_groups_populated_on_get() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "p", &[]).expect("user");
        db.group_create("alpha").expect("g1");
        db.group_create("beta").expect("g2");
        db.group_member_add("alpha", "alice").expect("add1");
        db.group_member_add("beta", "alice").expect("add2");
        let u = db.user_get("alice").expect("get").expect("some");
        assert!(u.groups.contains(&"alpha".to_string()));
        assert!(u.groups.contains(&"beta".to_string()));
    }

    // ── Refresh token ops ─────────────────────────────────────────────────────

    #[test]
    fn test_refresh_token_store_and_verify() {
        let (db, _f) = tmp_db();
        let u = db.user_create_test("alice", "p", &[]).expect("user");
        db.refresh_token_store(&u.id, "hash1", i64::MAX)
            .expect("store");
        let uid = db
            .refresh_token_verify("hash1")
            .expect("verify")
            .expect("some");
        assert_eq!(uid, u.id);
    }

    #[test]
    fn test_refresh_token_expired() {
        let (db, _f) = tmp_db();
        let u = db.user_create_test("alice", "p", &[]).expect("user");
        // expires_at = 1 (far in the past)
        db.refresh_token_store(&u.id, "hash_exp", 1).expect("store");
        let r = db.refresh_token_verify("hash_exp").expect("verify");
        assert!(r.is_none());
    }

    #[test]
    fn test_refresh_token_revoke() {
        let (db, _f) = tmp_db();
        let u = db.user_create_test("alice", "p", &[]).expect("user");
        db.refresh_token_store(&u.id, "tok", i64::MAX)
            .expect("store");
        db.refresh_token_revoke("tok").expect("revoke");
        let r = db.refresh_token_verify("tok").expect("verify");
        assert!(r.is_none());
    }

    #[test]
    fn test_refresh_tokens_revoke_all() {
        let (db, _f) = tmp_db();
        let u = db.user_create_test("alice", "p", &[]).expect("user");
        db.refresh_token_store(&u.id, "tok1", i64::MAX).expect("s1");
        db.refresh_token_store(&u.id, "tok2", i64::MAX).expect("s2");
        db.refresh_tokens_revoke_all(&u.id).expect("revoke all");
        assert!(db.refresh_token_verify("tok1").expect("v1").is_none());
        assert!(db.refresh_token_verify("tok2").expect("v2").is_none());
    }

    /// The rotation step ends every user's refresh rows, not one user's.
    #[test]
    fn test_sessions_revoke_all_deletes_every_users_rows() {
        let (db, _f) = tmp_db();
        let alice = db.user_create_test("alice", "p", &[]).expect("alice");
        let bob = db.user_create_test("bob", "p", &[]).expect("bob");
        db.refresh_token_store(&alice.id, "a1", i64::MAX)
            .expect("a1");
        db.refresh_token_store(&alice.id, "a2", i64::MAX)
            .expect("a2");
        db.refresh_token_store(&bob.id, "b1", i64::MAX).expect("b1");
        let deleted = db.sessions_revoke_all().expect("revoke all");
        assert_eq!(deleted, 3, "every refresh row is deleted");
        assert!(db.refresh_token_verify("a1").expect("a1").is_none());
        assert!(db.refresh_token_verify("a2").expect("a2").is_none());
        assert!(db.refresh_token_verify("b1").expect("b1").is_none());
    }

    // ── Concurrent open (WAL allows multiple readers + one writer) ───────────

    #[test]
    fn test_concurrent_open_no_corruption() {
        let f = NamedTempFile::new().expect("tempfile");
        let path = f.path().to_path_buf();

        let db1 = Db::open(&path).expect("db1");
        let db2 = Db::open(&path).expect("db2");

        // Interleave writes
        db1.user_create_test("alice", "pass_a", &["admin"])
            .expect("alice");
        db2.user_create_test("bob", "pass_b", &["user"])
            .expect("bob");
        db1.user_create_test("carol", "pass_c", &[]).expect("carol");

        // Both connections see all rows
        let list1 = db1.user_list().expect("list1");
        let list2 = db2.user_list().expect("list2");
        assert_eq!(list1.len(), 3);
        assert_eq!(list2.len(), 3);
    }

    // ── API token ops ─────────────────────────────────────────────────────────

    #[test]
    fn test_api_token_create_and_list() {
        let (db, _f) = tmp_db();
        let u = db.user_create_test("alice", "pass", &[]).expect("user");
        let tok = db
            .api_token_create(&u.id, "alice", "ci-deploy", "hash1", i64::MAX)
            .expect("create");
        assert_eq!(tok.user_id, u.id);
        assert_eq!(tok.username, "alice");
        assert_eq!(tok.name, "ci-deploy");

        let list = db.api_token_list("alice").expect("list");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, tok.id);
        assert_eq!(list[0].name, "ci-deploy");
    }

    #[test]
    fn test_api_token_list_multiple() {
        let (db, _f) = tmp_db();
        let u = db.user_create_test("bob", "pass", &[]).expect("user");
        db.api_token_create(&u.id, "bob", "token-a", "hash_a", i64::MAX)
            .expect("a");
        db.api_token_create(&u.id, "bob", "token-b", "hash_b", i64::MAX)
            .expect("b");
        let list = db.api_token_list("bob").expect("list");
        assert_eq!(list.len(), 2);
        assert!(list.iter().any(|t| t.name == "token-a"));
        assert!(list.iter().any(|t| t.name == "token-b"));
    }

    #[test]
    fn test_api_token_list_empty() {
        let (db, _f) = tmp_db();
        db.user_create_test("carol", "pass", &[]).expect("user");
        let list = db.api_token_list("carol").expect("list");
        assert!(list.is_empty());
    }

    #[test]
    fn test_api_token_list_unknown_user() {
        let (db, _f) = tmp_db();
        let err = db.api_token_list("ghost").expect_err("should fail");
        assert!(matches!(err, AuthError::UserNotFound(_)));
    }

    #[test]
    fn test_api_token_revoke() {
        let (db, _f) = tmp_db();
        let u = db.user_create_test("alice", "pass", &[]).expect("user");
        let tok = db
            .api_token_create(&u.id, "alice", "my-token", "hashX", i64::MAX)
            .expect("create");
        db.api_token_revoke(&tok.id).expect("revoke");
        let list = db.api_token_list("alice").expect("list");
        assert!(list.is_empty());
    }

    /// `api_token_verify` sees a live row and not a revoked one or an expired
    /// one, the shape the check route relies on to make `token revoke` real.
    #[test]
    fn test_api_token_verify() {
        let (db, _f) = tmp_db();
        let u = db.user_create_test("alice", "pass", &[]).expect("user");
        let tok = db
            .api_token_create(&u.id, "alice", "live", "hash-live", i64::MAX)
            .expect("create");
        let expired = db
            .api_token_create(&u.id, "alice", "expired", "hash-expired", 1)
            .expect("create");

        assert_eq!(
            db.api_token_verify("hash-live").expect("verify"),
            Some(u.id.clone())
        );
        assert!(
            db.api_token_verify("hash-expired")
                .expect("verify")
                .is_none(),
            "an expired API token must not verify"
        );
        db.api_token_revoke(&tok.id).expect("revoke");
        assert!(
            db.api_token_verify("hash-live").expect("verify").is_none(),
            "a revoked API token must not verify"
        );
        let _ = expired;
    }

    // ── Account lock ops ────────────────────────────────────────────────────

    /// A fresh account has no failures and no lock.
    #[test]
    fn test_account_lock_status_defaults_to_unlocked() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "pass", &[]).expect("user");
        let lock = db.account_lock_status("alice").expect("status");
        assert!(!lock.is_locked(crate::jwt::now_secs()));
        assert_eq!(lock.failures, 0);
    }

    /// The delay doubles per failure and stops at the cap: with an initial of
    /// one second and a cap of eight it is 1, 2, 4, 8, 8.
    #[test]
    fn test_progressive_delay_doubles_and_caps() {
        assert_eq!(progressive_delay(1, 8, 1), 1);
        assert_eq!(progressive_delay(1, 8, 2), 2);
        assert_eq!(progressive_delay(1, 8, 3), 4);
        assert_eq!(progressive_delay(1, 8, 4), 8);
        assert_eq!(progressive_delay(1, 8, 5), 8);
        assert_eq!(progressive_delay(1, 900, 11), 900, "1024 is capped");
        assert_eq!(progressive_delay(5, 900, 1), 5);
        assert_eq!(
            progressive_delay(0, 0, 1),
            1,
            "the initial is floored at one"
        );
        assert_eq!(
            progressive_delay(1, 900, 100),
            900,
            "a huge count must not overflow the cap"
        );
    }

    /// Each failure locks the account, the count grows, and a correct password
    /// clears the count.
    #[test]
    fn test_account_lock_doubles_the_delay_and_clear_resets() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "pass", &[]).expect("user");
        for i in 1..=5u32 {
            let lock = db
                .account_lock_record_failure("alice", 1, 8)
                .expect("record");
            assert_eq!(lock.failures, i, "failure {i} must be recorded");
            // `locked_until` is `last_failure_at + delay`, and the delay is at
            // least one second, so this is true without a fresh clock read that
            // could cross the second boundary and make the first one-second
            // lock look expired.
            assert!(
                lock.locked_until > lock.last_failure_at,
                "failure {i} must lock the account"
            );
        }

        db.account_lock_clear("alice").expect("clear");
        let lock = db.account_lock_status("alice").expect("status");
        assert!(!lock.is_locked(crate::jwt::now_secs()));
        assert_eq!(lock.failures, 0, "a success clears the count");
    }

    /// A failure after the whole cap window has passed restarts the count at
    /// one, so a trickle slower than the cap never climbs past the base delay.
    #[test]
    fn test_account_lock_restarts_after_the_window_passes() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "pass", &[]).expect("user");
        for _ in 0..3 {
            db.account_lock_record_failure("alice", 1, 64)
                .expect("record");
        }
        assert_eq!(db.account_lock_status("alice").expect("status").failures, 3);
        // Move the previous failure past the 64-second cap window and fail once
        // more: the series restarts.
        db.account_lock_set_locked_until("alice", crate::jwt::now_secs() - 65)
            .expect("age the failure past the window");
        let lock = db
            .account_lock_record_failure("alice", 1, 64)
            .expect("record");
        assert_eq!(
            lock.failures, 1,
            "a failure after the whole window restarts at one"
        );
    }

    /// A failure after the growing lock has ended but still inside the cap
    /// window is consecutive: the series keeps climbing, so an attacker who
    /// waits out each short lock cannot reset the count to one every time.
    #[test]
    fn test_account_lock_keeps_climbing_after_the_lock_but_inside_the_window() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "pass", &[]).expect("user");
        db.account_lock_record_failure("alice", 1, 64)
            .expect("the first failure");
        // The one-second lock has ended, but the previous failure is still
        // inside the 64-second window.
        db.account_lock_set_locked_until("alice", crate::jwt::now_secs() - 2)
            .expect("expire the lock only");
        let lock = db
            .account_lock_record_failure("alice", 1, 64)
            .expect("record");
        assert_eq!(
            lock.failures, 2,
            "a failure inside the window continues the series"
        );
    }

    /// `account_lock_unlock` ends the lock and resets the count.
    #[test]
    fn test_account_lock_unlock() {
        let (db, _f) = tmp_db();
        db.user_create_test("alice", "pass", &[]).expect("user");
        db.account_lock_record_failure("alice", 1, 64)
            .expect("record");
        assert!(db
            .account_lock_status("alice")
            .expect("status")
            .is_locked(crate::jwt::now_secs()));
        db.account_lock_unlock("alice").expect("unlock");
        let lock = db.account_lock_status("alice").expect("status");
        assert!(!lock.is_locked(crate::jwt::now_secs()));
        assert_eq!(lock.failures, 0);
    }

    // ── Session revocation ───────────────────────────────────────────────────

    /// A fresh account accepts every session token (the timestamp is zero), and
    /// `sessions_revoke_for_user` moves it to now.
    #[test]
    fn test_sessions_revoke_for_user_bumps_the_timestamp() {
        let (db, _f) = tmp_db();
        let user = db.user_create_test("alice", "pass", &[]).expect("user");
        let before = db
            .user_sessions_valid_after(&user.id)
            .expect("read the timestamp");
        assert_eq!(before, 0, "a fresh account must accept every session");

        db.sessions_revoke_for_user(&user.id).expect("revoke");
        let after = db
            .user_sessions_valid_after(&user.id)
            .expect("read the timestamp");
        assert!(
            after > 0 && after >= crate::jwt::now_secs() - 1,
            "the timestamp must move to now, got {after}"
        );
    }

    /// `sessions_revoke_all` moves every user's timestamp and deletes every
    /// refresh row.
    #[test]
    fn test_sessions_revoke_all_ends_every_session_and_refresh_row() {
        let (db, _f) = tmp_db();
        let alice = db.user_create_test("alice", "pass", &[]).expect("user");
        let bob = db.user_create_test("bob", "pass", &[]).expect("user");
        db.refresh_token_store(&alice.id, "hash-a", i64::MAX)
            .expect("store");
        db.refresh_token_store(&bob.id, "hash-b", i64::MAX)
            .expect("store");

        let deleted = db.sessions_revoke_all().expect("revoke all");
        assert_eq!(deleted, 2, "both refresh rows must be deleted");
        assert!(db.user_sessions_valid_after(&alice.id).expect("read") > 0);
        assert!(db.user_sessions_valid_after(&bob.id).expect("read") > 0);
        assert!(db.refresh_token_verify("hash-a").expect("verify").is_none());
    }

    #[test]
    fn test_api_token_revoke_not_found() {
        let (db, _f) = tmp_db();
        let err = db
            .api_token_revoke("nonexistent-id")
            .expect_err("should fail");
        assert!(matches!(err, AuthError::ApiTokenNotFound(_)));
    }

    #[test]
    fn test_api_token_cascade_on_user_delete() {
        let (db, _f) = tmp_db();
        let u = db.user_create_test("alice", "pass", &[]).expect("user");
        db.api_token_create(&u.id, "alice", "tok", "hashY", i64::MAX)
            .expect("create");
        db.user_delete("alice").expect("delete");
        // After user deletion, api_token_list errors with UserNotFound (user is gone)
        let err = db.api_token_list("alice").expect_err("user gone");
        assert!(matches!(err, AuthError::UserNotFound(_)));
    }

    #[test]
    fn test_api_token_hash_unique() {
        let (db, _f) = tmp_db();
        let u = db.user_create_test("alice", "pass", &[]).expect("user");
        db.api_token_create(&u.id, "alice", "tok-1", "same_hash", i64::MAX)
            .expect("first");
        // Same hash must fail (UNIQUE constraint on token_hash)
        let err = db
            .api_token_create(&u.id, "alice", "tok-2", "same_hash", i64::MAX)
            .expect_err("duplicate hash");
        assert!(matches!(err, AuthError::Db(_)));
    }

    /// Only SQLite's two lock codes are retryable. A caller that treats every
    /// `SqliteFailure` as busy would retry a constraint failure forever.
    #[test]
    fn is_busy_is_true_only_for_busy_and_locked() {
        let failed = |code| {
            AuthError::from(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                None,
            ))
        };
        assert!(
            failed(rusqlite::ffi::SQLITE_BUSY).is_busy(),
            "SQLITE_BUSY is a lock"
        );
        assert!(
            failed(rusqlite::ffi::SQLITE_LOCKED).is_busy(),
            "SQLITE_LOCKED is a lock"
        );
        assert!(
            !failed(rusqlite::ffi::SQLITE_CONSTRAINT).is_busy(),
            "a constraint failure is not a lock"
        );
        assert!(
            !AuthError::UserNotFound("alice".to_string()).is_busy(),
            "an answered row is not a lock"
        );
    }

    // ── Passkey storage ───────────────────────────────────────────────────────

    #[test]
    fn a_passkey_stores_lists_and_deletes() {
        let (db, _f) = tmp_db();
        let user = db.user_create_test("alice", "pass", &[]).expect("create");
        db.passkey_store("cred-1", &user.id, "phone", "{\"k\":1}")
            .expect("store");

        assert!(db.passkey_cred_id_exists("cred-1").expect("exists"));
        assert!(
            !db.passkey_cred_id_exists("cred-2").expect("absent"),
            "an unknown credential id is absent"
        );

        let list = db.passkey_list(&user.id).expect("list");
        assert_eq!(list.len(), 1, "one row: {list:?}");
        assert_eq!(list[0].cred_id, "cred-1");
        assert_eq!(list[0].name, "phone");
        assert_eq!(list[0].credential, "{\"k\":1}");

        assert!(db.passkey_delete("cred-1").expect("delete"));
        assert!(!db.passkey_delete("cred-1").expect("delete again"), "gone");
        assert!(db.passkey_list(&user.id).expect("list").is_empty());
    }

    #[test]
    fn a_passkey_update_changes_the_credential_and_names_an_absent_one() {
        let (db, _f) = tmp_db();
        let user = db.user_create_test("alice", "pass", &[]).expect("create");
        db.passkey_store("cred-1", &user.id, "phone", "{\"counter\":0}")
            .expect("store");

        db.passkey_update_credential("cred-1", "{\"counter\":1}")
            .expect("update");
        assert_eq!(
            db.passkey_list(&user.id).expect("list")[0].credential,
            "{\"counter\":1}",
            "the counter advanced"
        );

        let err = db
            .passkey_update_credential("absent", "{}")
            .expect_err("an absent credential id");
        assert!(matches!(err, AuthError::PasskeyNotFound(_)), "{err:?}");
    }

    /// Deleting a user removes their passkeys through the foreign key.
    #[test]
    fn deleting_a_user_removes_their_passkeys() {
        let (db, _f) = tmp_db();
        let user = db.user_create_test("alice", "pass", &[]).expect("create");
        db.passkey_store("cred-1", &user.id, "phone", "{}")
            .expect("store");
        db.user_delete("alice").expect("delete");
        assert!(
            !db.passkey_cred_id_exists("cred-1").expect("exists"),
            "the cascade removed the passkey"
        );
    }

    // ── Enrolment codes ───────────────────────────────────────────────────────

    #[test]
    fn an_enrolment_code_redeems_once() {
        let (db, _f) = tmp_db();
        let user = db.user_create_test("alice", "pass", &[]).expect("create");
        let now = crate::jwt::now_secs();
        db.enrolment_code_issue(&user.id, "hash-1", now + 900)
            .expect("issue");

        assert_eq!(
            db.enrolment_code_redeem("hash-1")
                .expect("redeem")
                .as_deref(),
            Some(user.id.as_str()),
            "the first redemption names the account"
        );
        assert!(
            db.enrolment_code_redeem("hash-1")
                .expect("redeem")
                .is_none(),
            "the second redemption is refused"
        );
    }

    #[test]
    fn an_expired_enrolment_code_is_refused() {
        let (db, _f) = tmp_db();
        let user = db.user_create_test("alice", "pass", &[]).expect("create");
        db.enrolment_code_issue(&user.id, "hash-1", 1)
            .expect("issue");
        assert!(
            db.enrolment_code_redeem("hash-1")
                .expect("redeem")
                .is_none(),
            "an expired code answers none"
        );
    }

    #[test]
    fn an_unknown_enrolment_code_is_refused() {
        let (db, _f) = tmp_db();
        assert!(
            db.enrolment_code_redeem("absent")
                .expect("redeem")
                .is_none(),
            "an unknown code answers none"
        );
    }

    // ── The WebAuthn engine ────────────────────────────────────────────────────

    #[test]
    #[cfg(feature = "webauthn")]
    fn the_webauthn_engine_refuses_a_wrong_relying_party_id() {
        let err = crate::webauthn::Webauthn::new(
            "evil.example.net",
            &["https://example.com".to_string()],
            "example.com",
        )
        .expect_err("the rp_id is not an effective domain of the origin");
        assert!(err.to_string().contains("rp_id"), "{err}");
    }

    #[test]
    #[cfg(feature = "webauthn")]
    fn the_webauthn_engine_accepts_a_valid_pair() {
        let wauthn = crate::webauthn::Webauthn::new(
            "example.com",
            &["https://example.com".to_string()],
            "example.com",
        )
        .expect("a valid rp id and origin");
        let origins = wauthn.allowed_origins();
        assert_eq!(origins.len(), 1, "one allowed origin");
        assert_eq!(origins[0].as_str(), "https://example.com/");
    }

    #[test]
    #[cfg(feature = "webauthn")]
    fn the_webauthn_engine_accepts_every_origin_in_the_list() {
        let wauthn = crate::webauthn::Webauthn::new(
            "example.com",
            &[
                "https://example.com".to_string(),
                "https://sub.example.com".to_string(),
            ],
            "example.com",
        )
        .expect("a valid rp id and a list of origins");
        let origins = wauthn.allowed_origins();
        assert_eq!(origins.len(), 2, "two allowed origins");
        assert_eq!(origins[0].as_str(), "https://example.com/");
        assert_eq!(origins[1].as_str(), "https://sub.example.com/");
    }

    #[test]
    #[cfg(feature = "webauthn")]
    fn the_webauthn_engine_refuses_an_empty_origin_list() {
        let err = crate::webauthn::Webauthn::new("example.com", &[], "example.com")
            .expect_err("an empty origin list is refused");
        assert!(err.to_string().contains("rp_origins"), "{err}");
    }
}
