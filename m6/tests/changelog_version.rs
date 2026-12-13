//! The Debian changelog is written from the workspace version by
//! `tools/gen-deb-changelog.sh`, never committed with one hardcoded. A
//! committed file says one version forever and drifts on the next bump, so the
//! changelog's first line is asserted against the workspace version the build
//! actually uses.

use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the m6 crate sits in the workspace")
        .to_path_buf()
}

/// Run the generator and return the changelog it wrote, decompressed.
fn generate() -> String {
    let script = workspace_root().join("tools/gen-deb-changelog.sh");
    let tmp = std::env::var_os("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let out = tmp.join("changelog_version_test.gz");
    let _ = std::fs::remove_file(&out);

    let run = Command::new("bash")
        .arg(&script)
        .arg(&out)
        .output()
        .unwrap_or_else(|e| panic!("run {}: {e}", script.display()));
    assert!(
        run.status.success(),
        "the generator failed:\n{}",
        String::from_utf8_lossy(&run.stderr)
    );

    let read = Command::new("gzip")
        .arg("-dc")
        .arg(&out)
        .output()
        .expect("decompress the generated changelog");
    assert!(read.status.success(), "gzip -dc failed");
    String::from_utf8(read.stdout).expect("changelog is UTF-8")
}

#[test]
fn the_changelog_carries_the_workspace_version() {
    let text = generate();
    let version = env!("CARGO_PKG_VERSION");
    assert!(
        text.starts_with(&format!("m6 ({version}) unstable; urgency=medium\n")),
        "the changelog does not name the workspace version:\n{text}"
    );
}

#[test]
fn the_changelog_ends_with_the_maintainer_trailer() {
    let text = generate();
    assert!(
        text.contains(" -- Matthew P. Grosvenor <mgrosvenor@users.noreply.github.com>  "),
        "the changelog lacks the maintainer trailer:\n{text}"
    );
}
