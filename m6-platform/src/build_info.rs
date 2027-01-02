//! The identity a crate was built from: its version, commit, dirty flag and
//! on-main flag.
//!
//! Every m6 crate linked into a binary carries the constants its own build
//! script emitted. [`identity`] answers for m6-platform, [`linked`] answers for
//! this crate and its m6 dependencies, and m6-core re-exports both. A binary
//! prints its own identity first and then the list from [`linked`], so a mixed
//! build shows the two commits side by side.
//!
//! The build-script half lives in [`emit`], included from `build.rs` and from
//! this module.

include!("build_info/emit.rs");

/// One crate's build-time identity.
///
/// The fields are `&'static str` because they are `env!` constants and because
/// reading an identity costs no allocation beyond the formatted line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildIdentity {
    /// The package name, as Cargo writes `CARGO_PKG_NAME`.
    pub name: &'static str,
    /// The package version, as Cargo writes `CARGO_PKG_VERSION`.
    pub version: &'static str,
    /// The commit the crate was built from, twelve characters, or `unknown`.
    pub commit: &'static str,
    /// Whether a tracked file was modified or a change staged at build time.
    /// Untracked files do not count.
    pub dirty: bool,
    /// Whether HEAD is on the first-parent chain of `origin/main`. A dirty
    /// tree on main prints `X.Y.Z+`, so this is a fact of its own and not
    /// folded into [`release`](Self::release).
    pub on_main: bool,
}

impl BuildIdentity {
    /// Assemble one identity.
    pub const fn new(
        name: &'static str,
        version: &'static str,
        commit: &'static str,
        dirty: bool,
        on_main: bool,
    ) -> Self {
        Self {
            name,
            version,
            commit,
            dirty,
            on_main,
        }
    }

    /// Whether this is a release build: a clean tree whose HEAD is on the
    /// first-parent chain of `origin/main`. A release carries the bare
    /// `X.Y.Z` with no suffix.
    pub fn release(&self) -> bool {
        !self.dirty && self.on_main
    }

    /// The tag form: `v1.16.0` or `v1.16.0-rc.1`.
    ///
    /// This is `--version`. It carries no crate name, no commit and no
    /// dirty marker, so it matches the git tag exactly. The commit and the
    /// dirty marker belong to [`full`](Self::full).
    pub fn tag(&self) -> String {
        format!("v{}", self.version)
    }

    /// The full version string under the owner's scheme `X.Y.Z[-hash][+]`.
    ///
    /// A release build, a clean tree whose HEAD is on the first-parent chain of
    /// `origin/main`, reads the bare `X.Y.Z` with no suffix.
    /// A committed build off main reads `X.Y.Z-<commit>`, and a dirty tree
    /// appends `+`, so `X.Y.Z-<commit>+`.
    /// A dirty tree on main reads `X.Y.Z+` with no commit: the commit is the
    /// release line's own, and naming it would misread the build as off main.
    /// A source tarball has no git and reads `X.Y.Z-unknown`.
    pub fn full(&self) -> String {
        if self.release() {
            return self.version.to_string();
        }
        let mut full = String::with_capacity(self.version.len() + self.commit.len() + 2);
        full.push_str(self.version);
        if self.on_main {
            full.push('+');
        } else {
            full.push('-');
            full.push_str(self.commit);
            if self.dirty {
                full.push('+');
            }
        }
        full
    }

    /// The same identity under another name.
    ///
    /// A package can hold several binaries, so `--version-full` names the
    /// binary with `CARGO_BIN_NAME` at the binary's own call site and keeps
    /// the package's version and commit.
    pub const fn named(self, name: &'static str) -> Self {
        Self { name, ..self }
    }

    /// One `--version-full` line: `<crate> - <full version>`.
    pub fn line(&self) -> String {
        format!("{} - {}", self.name, self.full())
    }
}

/// The constants this crate's build script emitted.
///
/// The macro is exported so a crate that links m6-platform can name its own
/// constants from its own compilation. `env!` rather than `option_env!` is the
/// point: a crate with no build script fails to compile instead of reporting
/// another crate's identity.
#[macro_export]
macro_rules! build_identity {
    () => {
        $crate::build_info::BuildIdentity::new(
            env!("M6_BUILD_NAME"),
            env!("M6_BUILD_VERSION"),
            env!("M6_BUILD_COMMIT"),
            env!("M6_BUILD_DIRTY") == "1",
            env!("M6_BUILD_ON_MAIN") == "1",
        )
    };
}

/// This crate's identity, from the constants its build script emitted.
pub fn identity() -> BuildIdentity {
    build_identity!()
}

/// This crate's identity followed by its m6 dependencies' identities.
///
/// m6-platform is the bottom of the m6 stack and links no m6 crate, so its list
/// is itself alone. m6-log and m6-core prepend their own identity and pass their
/// dependencies to [`linked_from`].
pub fn linked() -> Vec<BuildIdentity> {
    vec![identity()]
}

/// An identity followed by each dependency list, keeping the first of each crate.
///
/// Dependencies are listed depth first in the order the caller names them. A
/// crate reached by two paths appears once, at its first position. The order is
/// stable, so `--version-full` output is deterministic.
pub fn linked_from(own: BuildIdentity, deps: &[Vec<BuildIdentity>]) -> Vec<BuildIdentity> {
    let mut out = vec![own];
    for list in deps {
        for id in list {
            if !out.iter().any(|seen| seen.name == id.name) {
                out.push(*id);
            }
        }
    }
    out
}

/// The lines `--version-full` prints, as strings a test can compare exactly.
///
/// The binary's own identity is first. A crate reached by two paths appears
/// once, so the list is the set of m6 crates in the binary in dependency order.
pub fn full_lines(own: BuildIdentity, linked: &[BuildIdentity]) -> Vec<String> {
    let mut seen = Vec::new();
    let mut lines = Vec::new();
    for id in std::iter::once(&own).chain(linked.iter()) {
        if seen.contains(&id.name) {
            continue;
        }
        seen.push(id.name);
        lines.push(id.line());
    }
    lines
}

/// One full version string parsed under the owner's scheme `X.Y.Z[-hash][+]`.
///
/// [`parse_version`] answers this, so every reader of a version string splits
/// it the same way: the monitor's drift and start-up checks, the version-flag
/// gate and the examples. See [`BuildIdentity::full`] for how the build rule
/// writes the string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedVersion {
    /// The version with the commit and the dirty marker dropped, so
    /// `1.16.0-rc.1` for `1.16.0-rc.1-aaaaaaaaaaaa` and for the same string
    /// with a trailing `+`.
    pub release: String,
    /// The twelve-character commit the string names, or `unknown` when it
    /// names one. `None` when it names none: a release's bare `X.Y.Z`, or a
    /// dirty tree on main's `X.Y.Z+`.
    pub commit: Option<String>,
    /// Whether the string ends in `+`, the dirty marker.
    pub dirty: bool,
}

/// Parse a full version string under the owner's scheme `X.Y.Z[-hash][+]`.
///
/// The commit is the last dash-separated token when it is twelve hexadecimal
/// characters or `unknown`, and a trailing `+` is the dirty marker. A string
/// with neither is a release, and the dirty flag is read even when the string
/// names no commit, so a dirty tree on main's `X.Y.Z+` is told from a clean
/// release's `X.Y.Z`.
pub fn parse_version(version: &str) -> ParsedVersion {
    let dirty = version.ends_with('+');
    let bare = version.strip_suffix('+').unwrap_or(version);
    let (release, commit) = match bare.rsplit_once('-') {
        Some((release, commit)) if is_commit(commit) => {
            (release.to_string(), Some(commit.to_string()))
        }
        _ => (bare.to_string(), None),
    };
    ParsedVersion {
        release,
        commit,
        dirty,
    }
}

/// Whether a token is a commit the owner's version scheme names: twelve
/// hexadecimal characters, or `unknown` when the build had no git.
fn is_commit(token: &str) -> bool {
    token == "unknown" || (token.len() == 12 && token.chars().all(|c| c.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(
        version: &'static str,
        commit: &'static str,
        dirty: bool,
        on_main: bool,
    ) -> BuildIdentity {
        BuildIdentity::new("m6-http", version, commit, dirty, on_main)
    }

    /// A release, a clean tree on main, is the bare version with no suffix.
    #[test]
    fn a_release_is_the_bare_version_with_no_suffix() {
        let release = id("1.16.0", "abc123def456", false, true);
        assert_eq!(release.tag(), "v1.16.0");
        assert_eq!(release.full(), "1.16.0");
    }

    /// A committed build off main carries the commit after a dash, and a
    /// prerelease stays where it was.
    #[test]
    fn a_committed_build_off_main_carries_the_commit_after_a_dash() {
        let off = id("1.16.0-rc.1", "abc123def456", false, false);
        assert_eq!(off.tag(), "v1.16.0-rc.1");
        assert_eq!(off.full(), "1.16.0-rc.1-abc123def456");
    }

    /// A dirty build off main appends `+`, and the tag form is unchanged.
    #[test]
    fn a_dirty_build_off_main_appends_a_plus_and_leaves_the_tag_alone() {
        let dirty = id("1.16.0-rc.1", "abc123def456", true, false);
        assert_eq!(dirty.tag(), "v1.16.0-rc.1");
        assert_eq!(dirty.full(), "1.16.0-rc.1-abc123def456+");
    }

    /// A dirty tree on main is not a release and carries `+` with no commit.
    #[test]
    fn a_dirty_tree_on_main_carries_only_a_plus() {
        let on_main = id("1.16.0", "abc123def456", true, true);
        assert_eq!(on_main.tag(), "v1.16.0");
        assert_eq!(on_main.full(), "1.16.0+");
    }

    /// A build without git says `-unknown`, off main and clean.
    #[test]
    fn a_build_without_git_says_unknown_after_a_dash() {
        let tarball = id("1.16.0-rc.1", "unknown", false, false);
        assert_eq!(tarball.full(), "1.16.0-rc.1-unknown");
    }

    /// One git command in `dir`, with no user or global config to change it.
    fn git_in(dir: &std::path::Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=m6", "-c", "user.email=m6@example.invalid"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?} failed");
    }

    /// A cargo git-dependency checkout holds an untracked `.cargo-ok`, so an
    /// untracked file must not make a build dirty. A modified tracked file and
    /// a staged new file must.
    #[test]
    fn dirty_means_a_tracked_change_not_an_untracked_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        let at = path.to_str().expect("utf-8 path");
        git_in(path, &["init", "-q"]);
        std::fs::write(path.join("lib.rs"), "fn one() {}\n").expect("write");
        git_in(path, &["add", "lib.rs"]);
        git_in(path, &["commit", "-q", "-m", "one"]);

        let (commit, dirty) = git_identity(at);
        assert_eq!(commit.len(), 12, "a twelve-character hash: {commit}");
        assert!(!dirty, "a clean checkout is clean");

        std::fs::write(path.join(".cargo-ok"), "{\"v\":1}").expect("write");
        assert!(!git_identity(at).1, "an untracked file is not dirty");

        std::fs::write(path.join("lib.rs"), "fn two() {}\n").expect("write");
        assert!(git_identity(at).1, "a modified tracked file is dirty");

        git_in(path, &["checkout", "-q", "--", "lib.rs"]);
        assert!(!git_identity(at).1, "restored, the tree is clean again");

        git_in(path, &["add", ".cargo-ok"]);
        assert!(git_identity(at).1, "a staged new file is dirty");
    }

    /// The rule this change exists for: prod must not run a hash or a dirty
    /// release. A clean tree whose HEAD is on main reports the bare `X.Y.Z`,
    /// with no dash and no commit.
    #[test]
    fn a_release_build_is_the_bare_version_with_no_suffix() {
        let release = BuildIdentity::new("m6-http", "1.21.0", "abc123def456", false, true);
        assert_eq!(release.full(), "1.21.0");
        assert_eq!(release.tag(), "v1.21.0");
    }

    /// A clean tree whose HEAD is on the first-parent chain of `origin/main`
    /// is a release.
    #[test]
    fn a_clean_tree_on_the_origin_main_first_parent_chain_is_a_release() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        let at = path.to_str().expect("utf-8 path");
        git_in(path, &["init", "-q", "-b", "main"]);
        std::fs::write(path.join("lib.rs"), "fn one() {}\n").expect("write");
        git_in(path, &["add", "lib.rs"]);
        git_in(path, &["commit", "-q", "-m", "one"]);
        git_in(path, &["update-ref", "refs/remotes/origin/main", "HEAD"]);

        assert!(on_main(at), "HEAD on origin/main is a release");
        assert!(
            !git_identity(at).1 && on_main(at),
            "a clean tree on origin/main is a release"
        );
    }

    /// A feature commit that a merge brought into main is an ancestor of
    /// `origin/main` but not on its first-parent chain, so it is not a release.
    #[test]
    fn a_feature_commit_merged_into_main_is_not_a_release() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        let at = path.to_str().expect("utf-8 path");
        git_in(path, &["init", "-q", "-b", "main"]);
        std::fs::write(path.join("lib.rs"), "fn one() {}\n").expect("write");
        git_in(path, &["add", "lib.rs"]);
        git_in(path, &["commit", "-q", "-m", "one"]);
        git_in(path, &["checkout", "-q", "-b", "topic"]);
        std::fs::write(path.join("lib.rs"), "fn two() {}\n").expect("write");
        git_in(path, &["commit", "-q", "-am", "two"]);
        git_in(path, &["checkout", "-q", "main"]);
        git_in(
            path,
            &["merge", "-q", "--no-ff", "topic", "-m", "merge topic"],
        );
        git_in(path, &["update-ref", "refs/remotes/origin/main", "HEAD"]);

        git_in(path, &["checkout", "-q", "topic"]);
        assert!(
            !on_main(at),
            "a merged feature commit is an ancestor of main but not a release"
        );

        git_in(path, &["checkout", "-q", "main"]);
        assert!(
            on_main(at),
            "main itself, after the merge, is on the first-parent chain"
        );
    }

    /// A local `main` with no `origin/main` is not a release: a cargo
    /// git-dependency checkout pins one commit and must not mark it released.
    #[test]
    fn a_local_main_without_origin_main_is_not_a_release() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        let at = path.to_str().expect("utf-8 path");
        git_in(path, &["init", "-q", "-b", "main"]);
        std::fs::write(path.join("lib.rs"), "fn one() {}\n").expect("write");
        git_in(path, &["add", "lib.rs"]);
        git_in(path, &["commit", "-q", "-m", "one"]);

        assert!(!on_main(at), "no origin/main means not on main");
        assert!(
            !(!git_identity(at).1 && on_main(at)),
            "no origin/main means not a release"
        );
    }

    /// A dirty tree is not a release, even when its HEAD is on `origin/main`.
    #[test]
    fn a_dirty_tree_on_origin_main_is_not_a_release() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        let at = path.to_str().expect("utf-8 path");
        git_in(path, &["init", "-q", "-b", "main"]);
        std::fs::write(path.join("lib.rs"), "fn one() {}\n").expect("write");
        git_in(path, &["add", "lib.rs"]);
        git_in(path, &["commit", "-q", "-m", "one"]);
        git_in(path, &["update-ref", "refs/remotes/origin/main", "HEAD"]);

        assert!(
            !git_identity(at).1 && on_main(at),
            "a clean tree on origin/main is a release"
        );

        std::fs::write(path.join("lib.rs"), "fn two() {}\n").expect("write");
        assert!(
            !(!git_identity(at).1 && on_main(at)),
            "a modified tracked file is dirty, so the tree is not a release"
        );
    }

    #[test]
    fn version_full_names_each_crate_once_in_order() {
        let own = id("1.16.0-rc.1", "abc123def456", false, false);
        let core = BuildIdentity::new("m6-core", "1.16.0-rc.1", "abc123def456", false, false);
        let log = BuildIdentity::new("m6-log", "1.16.0-rc.1", "abc123def456", false, false);
        let lines = full_lines(own, &[own, core, log, core]);
        assert_eq!(
            lines,
            vec![
                "m6-http - 1.16.0-rc.1-abc123def456",
                "m6-core - 1.16.0-rc.1-abc123def456",
                "m6-log - 1.16.0-rc.1-abc123def456",
            ]
        );
    }

    /// One parser splits the owner's scheme `X.Y.Z[-hash][+]` for every reader,
    /// so the commit and the dirty flag are read the same way by the monitor,
    /// the version-flag gate and the examples. The commit is the last
    /// dash-separated twelve-hex token, or `unknown`; a trailing `+` is the
    /// dirty marker. A release names neither, and a dirty tree on main names a
    /// `+` with no commit.
    #[test]
    fn the_parser_splits_the_owners_version_scheme() {
        let cases: &[(&str, &str, Option<&str>, bool)] = &[
            ("1.16.0", "1.16.0", None, false),
            ("1.16.0-abc123def456", "1.16.0", Some("abc123def456"), false),
            ("1.16.0-abc123def456+", "1.16.0", Some("abc123def456"), true),
            ("1.16.0+", "1.16.0", None, true),
            ("1.16.0-unknown", "1.16.0", Some("unknown"), false),
            (
                "1.16.0-rc.1-abc123def456",
                "1.16.0-rc.1",
                Some("abc123def456"),
                false,
            ),
        ];
        for (input, release, commit, dirty) in cases {
            let parsed = parse_version(input);
            assert_eq!(parsed.release, *release, "{input}");
            assert_eq!(parsed.commit.as_deref(), *commit, "{input}");
            assert_eq!(parsed.dirty, *dirty, "{input}");
        }
    }
}
