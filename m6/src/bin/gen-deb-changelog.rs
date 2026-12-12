//! Write the Debian changelog cargo-deb packages, gzipped, for the workspace
//! version.
//!
//! Run it before `cargo deb -p m6`. The changelog must name the version
//! cargo-deb builds, which is the workspace version, so the file is written
//! here rather than committed: a committed file hardcodes one version and
//! drifts on the next release. The file lands at `target/m6-deb/changelog.gz`,
//! the path `m6/Cargo.toml` declares as an asset, or at the path given as the
//! one argument.

use std::path::PathBuf;
use std::process::Command;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target/m6-deb/changelog.gz")
        });
    let date = rfc5322_date()?;
    let text = m6::changelog(env!("CARGO_PKG_VERSION"), &date);

    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let plain = out.with_file_name("changelog");
    std::fs::write(&plain, &text)?;
    let gz = Command::new("gzip")
        .args(["-9", "-n", "-f"])
        .arg(&plain)
        .status()?;
    if !gz.success() {
        return Err("gzip failed".into());
    }
    Ok(())
}

/// The RFC 5322 date the changelog trailer wants, from the standard `date`
/// tool. Debian changelog dates carry the weekday, so the build writes the
/// real date rather than committing a fixed one.
fn rfc5322_date() -> Result<String, Box<dyn std::error::Error>> {
    let out = Command::new("date").arg("-R").output()?;
    if !out.status.success() {
        return Err("date -R failed".into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}
