//! The `m6` Debian package.
//!
//! This crate is a packaging crate, not a Rust library with real code: it is
//! the workspace member cargo-deb reads to build the one `.deb` that ships the
//! eight m6 application binaries, their systemd template units, the `m6`
//! group, one system user per serving daemon, the shared `/etc/m6` and
//! `/run/m6` directories, and example configs under `/usr/share/m6/examples`.
//! Its only code is [`changelog`], the Debian changelog written from the
//! version at build time, and the `gen-deb-changelog` binary that writes it.
//!
//! The installed layout, the install and upgrade steps, and the reasons for
//! one package rather than one per application are in `docs/m6-install.md`.

/// The Debian changelog for a version, as a Debian native package.
///
/// The package has no Debian revision, so lintian wants the changelog at
/// `/usr/share/doc/m6/changelog.gz` and a native package's first line names
/// the package version. That version is the workspace version, which is why
/// the changelog is written from it at build time: a committed file would
/// hardcode one version and drift on the next bump. The text is what the
/// former committed `debian/changelog` held, with the version and the date
/// filled in by the caller.
pub fn changelog(version: &str, date: &str) -> String {
    let mut text = String::new();
    text.push_str(&format!("m6 ({version}) unstable; urgency=medium\n"));
    text.push('\n');
    text.push_str(
        "  * The Debian package: the eight applications, their systemd template units,\n",
    );
    text.push_str("    the m6 group and one system user per serving daemon, the shared /etc/m6\n");
    text.push_str("    and /run/m6 directories and the example configs under /usr/share/m6.\n");
    text.push_str("    The version is the workspace version with no Debian revision.\n");
    text.push('\n');
    text.push_str(&format!(
        " -- Matthew P. Grosvenor <mgrosvenor@users.noreply.github.com>  {date}\n"
    ));
    text
}
