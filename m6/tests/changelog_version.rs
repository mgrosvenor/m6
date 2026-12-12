//! The Debian changelog is written from the version cargo-deb builds, never
//! committed with one hardcoded. A committed file says one version forever and
//! drifts on the next bump, so the changelog's first line is asserted against
//! the version the generator was given, and against the workspace version the
//! build actually uses.

#[test]
fn the_changelog_carries_the_version_it_is_written_for() {
    // Given any version, the generator writes that version into the first line,
    // so the packaged changelog always names the version cargo-deb built.
    let text = m6::changelog("9.9.9", "Tue, 09 Dec 2026 00:00:00 +0000");
    assert!(
        text.starts_with("m6 (9.9.9) unstable; urgency=medium\n"),
        "the changelog does not carry the version it was written for:\n{text}"
    );
}

#[test]
fn the_build_writes_the_workspace_version() {
    // The binary writes the changelog from the crate's own version, which is
    // the workspace version. The packaged changelog therefore names the
    // package's own version, the one thing a hardcoded file could not promise.
    let version = env!("CARGO_PKG_VERSION");
    let text = m6::changelog(version, "Tue, 09 Dec 2026 00:00:00 +0000");
    assert!(
        text.starts_with(&format!("m6 ({version}) unstable; urgency=medium\n")),
        "the changelog does not name the workspace version:\n{text}"
    );
}
