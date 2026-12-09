//! A login for an unknown username and a login for a wrong password take the
//! same time.
//!
//! The login route answers the two identically on purpose: the missing-user
//! path verifies the password against a fixed cost-12 bcrypt hash, so it does
//! the same expensive work as a real user with the wrong password, and the
//! answer never says which of the two failed. This test measures the two at
//! the endpoint with the dudect method and fails when the timing distributions
//! differ.
//!
//! It is `#[ignore]`: it measures wall-clock time over the wire, so it must
//! run alone on a quiet machine. The `timing` job in
//! `.github/workflows/ci.yml` runs it in release mode, and nowhere else runs
//! it.

#![allow(
    clippy::disallowed_methods,
    reason = "test code: threads, sleeps and blocking clients drive the service from outside"
)]

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use m6_core::testkit::{binary, read_one, wait, Service};

/// Samples per class. Each sample is one cost-12 bcrypt verify, so the test
/// trades wall time for a tighter t-value; the cost-12 work is the point.
const SAMPLES: usize = 80;

/// The dudect threshold on the absolute t-value.
const THRESHOLD: f64 = 4.5;

// ─── Fixtures ─────────────────────────────────────────────────────────────────

fn generate_test_rsa_keys() -> (String, String) {
    let dir = tempfile::Builder::new()
        .prefix("auth-timing-")
        .tempdir_in(m6_core::testkit::socket_scratch_root())
        .unwrap();
    let key_path = dir.path().join("test.key");
    let pub_path = dir.path().join("test.pub");

    let generated = Command::new("openssl")
        .args(["genrsa", "-out"])
        .arg(&key_path)
        .arg("2048")
        .output()
        .expect("openssl genrsa");
    assert!(generated.status.success(), "openssl genrsa failed");
    let exported = Command::new("openssl")
        .args(["rsa", "-in"])
        .arg(&key_path)
        .args(["-pubout", "-out"])
        .arg(&pub_path)
        .output()
        .expect("openssl rsa -pubout");
    assert!(exported.status.success(), "openssl rsa -pubout failed");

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

fn setup(id: &str) -> TestEnv {
    let temp = tempfile::Builder::new()
        .prefix("auth-timing-")
        .tempdir_in(m6_core::testkit::socket_scratch_root())
        .unwrap();
    let key_dir = tempfile::Builder::new()
        .prefix("auth-timing-")
        .tempdir_in(m6_core::testkit::socket_scratch_root())
        .unwrap();
    let site_dir = temp.path().to_path_buf();
    let config_path = site_dir.join("m6-auth-test.conf");

    let (private_pem, public_pem) = generate_test_rsa_keys();
    let private_key_path = key_dir.path().join("auth.pem");
    let public_key_path = key_dir.path().join("auth.pub");
    std::fs::write(&private_key_path, &private_pem).unwrap();
    std::fs::write(&public_key_path, &public_pem).unwrap();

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

[rate_limit]
max_attempts = 1000000
"#,
        db_path,
        private_key_path.display(),
        public_key_path.display(),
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
    svc.wait_for_path(&env.socket_path, m6_core::testkit::STARTUP_BOUND);
    svc.wait_for_started(m6_core::testkit::STARTUP_BOUND);
    assert!(
        wait::for_unix(&env.socket_path, m6_core::testkit::STARTUP_BOUND),
        "m6-auth-server created {} but never accepted\n--- output ---\n{}",
        env.socket_path.display(),
        svc.output()
    );
    svc
}

/// One JSON login request, timed from just before the write to the completed
/// response. Returns the elapsed nanoseconds and the response status.
fn timed_json_login(socket_path: &Path, username: &str, password: &str) -> (f64, u16) {
    let body = format!(r#"{{"username":"{username}","password":"{password}"}}"#);
    let request = format!(
        "POST /auth/login HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let mut stream = UnixStream::connect(socket_path)
        .unwrap_or_else(|e| panic!("connect {:?}: {}", socket_path, e));
    let start = Instant::now();
    stream.write_all(request.as_bytes()).unwrap();
    let resp = read_one(&mut stream, "POST").unwrap();
    let elapsed = start.elapsed().as_nanos() as f64;

    let head = String::from_utf8_lossy(&resp).to_ascii_lowercase();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (elapsed, status)
}

/// Welch's t-test between two equal-length samples.
fn welch_t(a: &[f64], b: &[f64]) -> f64 {
    let (n, m) = (a.len() as f64, b.len() as f64);
    let mean = |x: &[f64]| x.iter().sum::<f64>() / x.len() as f64;
    let var = |x: &[f64]| {
        let mu = mean(x);
        x.iter().map(|v| (v - mu) * (v - mu)).sum::<f64>() / (x.len() as f64 - 1.0)
    };
    (mean(a) - mean(b)) / (var(a) / n + var(b) / m).sqrt()
}

#[test]
#[ignore = "dudect timing test; runs alone in the CI timing job"]
fn unknown_user_and_wrong_password_take_the_same_time() {
    let env = setup("login-timing");

    // The user is seeded at the production cost, 12, so both the wrong-password
    // path and the missing-user path run one cost-12 verify, exactly as in a
    // deployed service.
    let db_path = env.site_dir.join("data/auth.db");
    let db = m6_auth::Db::open(&db_path).expect("open the database");
    db.user_create_with_cost("alice", "correct_pass", &["user"], 12)
        .expect("create the user at cost 12");

    let guard = spawn_server(&env);

    let mut unknown = Vec::with_capacity(SAMPLES);
    let mut wrong = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let (t_unknown, status_unknown) = timed_json_login(&env.socket_path, "ghost", "wrong_pass");
        assert_eq!(status_unknown, 401, "an unknown user must answer 401");
        // A wrong password records a growing account lock, so clear it after
        // every sample to keep each one on the unlocked wrong-password path.
        // The unknown user has no account row and never gains a lock.
        let (t_wrong, status_wrong) = timed_json_login(&env.socket_path, "alice", "wrong_pass");
        assert_eq!(status_wrong, 401, "a wrong password must answer 401");
        db.account_lock_clear("alice")
            .expect("clear the account lock");
        unknown.push(t_unknown);
        wrong.push(t_wrong);
    }
    drop(guard);

    let t = welch_t(&unknown, &wrong);
    let mean = |x: &[f64]| x.iter().sum::<f64>() / x.len() as f64 / 1e6;
    eprintln!(
        "login: t = {t:.2}, unknown-user {:.1} ms, wrong-password {:.1} ms",
        mean(&unknown),
        mean(&wrong)
    );
    assert!(
        t.abs() < THRESHOLD,
        "an unknown user and a wrong password take different times: |t| = {t:.2} >= {THRESHOLD}"
    );
}
