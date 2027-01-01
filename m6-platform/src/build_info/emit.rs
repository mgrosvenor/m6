// The build-script half of `super::build_info`.
//
// It is included by `m6-platform/build.rs` and by the module itself, so one
// implementation serves both callers. A crate that links m6-platform uses it
// as a build dependency and calls `emit` from its own `build.rs`.
//
// Cargo runs a build script once per crate, and `cargo:rustc-env` names a
// variable for that crate's compilation only. That is why every crate emits its
// own three constants. A binary that links two m6 crates built from different
// commits carries both answers, and `--version-full` shows the difference.

use std::process::{Command, Stdio};

/// Emit this crate's name, version, commit, dirty flag and on-main flag for
/// its build.
///
/// `cargo:rustc-env` writes a variable into the environment rustc sees when it
/// compiles this crate. `build_identity!` reads them back with `env!`, so a
/// missing build script is a compile error rather than a wrong answer at run
/// time.
///
/// A missing git, a directory outside a work tree and a repository with no
/// commit all fall back to the commit `unknown` and a clean tree. A source
/// tarball has no history and must still build.
pub fn emit() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let name = std::env::var("CARGO_PKG_NAME").unwrap_or_else(|_| "unknown".to_string());
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let (commit, dirty) = git_identity(&manifest_dir);
    check_release_tag(&manifest_dir, &version);
    let on_main = !dirty && on_main(&manifest_dir);

    println!("cargo:rustc-env=M6_BUILD_NAME={name}");
    println!("cargo:rustc-env=M6_BUILD_VERSION={version}");
    println!("cargo:rustc-env=M6_BUILD_COMMIT={commit}");
    println!("cargo:rustc-env=M6_BUILD_DIRTY={}", u8::from(dirty));
    println!("cargo:rustc-env=M6_BUILD_ON_MAIN={}", u8::from(on_main));

    // The commit and the index are what `rev-parse` and `status` read, so a new
    // commit or a staged change rebuilds the crate that carries the identity.
    // An unstaged change to a file in this package is caught by the directory
    // watch below. A change in another package is that package's own rebuild,
    // and the dirty flag describes the tree at this crate's build.
    if let Some(git_dir) = git(&manifest_dir, &["rev-parse", "--absolute-git-dir"]) {
        println!("cargo:rerun-if-changed={git_dir}/HEAD");
        println!("cargo:rerun-if-changed={git_dir}/index");
    }
    if !manifest_dir.is_empty() {
        println!("cargo:rerun-if-changed={manifest_dir}");
    }
}

/// What git says about the tree `dir` is in.
///
/// The short hash is twelve characters, the length `git rev-parse
/// --short=12` promises and long enough that two builds of this repository
/// cannot collide by accident.
///
/// Dirty means a tracked file is modified or a change is staged. An untracked
/// file does not count: cargo writes `.cargo-ok` into every git-dependency
/// checkout, so counting untracked files marked every build of a pinned
/// revision dirty.
fn git_identity(dir: &str) -> (String, bool) {
    let Some(commit) = git(dir, &["rev-parse", "--short=12", "HEAD"]).filter(|s| !s.is_empty())
    else {
        return ("unknown".to_string(), false);
    };
    let dirty = git(dir, &["status", "--porcelain", "--untracked-files=no"])
        .is_some_and(|s| !s.is_empty());
    (commit, dirty)
}

/// Whether HEAD is on `main`, preferring the remote.
///
/// The owner's version rule names `main`, not a tag: a clean tree whose HEAD
/// is on `main` prints the bare `X.Y.Z`, and anything else carries its commit
/// hash. A checkout prefers `origin/main` and falls back to the local `main`
/// when there is no remote. Git missing, no commit or no `main` ref is not on
/// main.
fn on_main(dir: &str) -> bool {
    if git(dir, &["merge-base", "--is-ancestor", "HEAD", "origin/main"]).is_some() {
        return true;
    }
    git(dir, &["merge-base", "--is-ancestor", "HEAD", "main"]).is_some()
}

/// A release tag at HEAD must agree with the Cargo version.
///
/// What is a release is decided by `on_main`, not by tags: a work branch on
/// its way to main is never a release, even one that happens to sit on a tag.
/// A tag at HEAD that disagrees with the Cargo version still fails the build,
/// rather than ship a binary that reports one version under another version's
/// tag. A crate whose version has no tag of its own in the repository (the
/// examples carry their own `0.1.0` and are never tagged) is not checked.
fn check_release_tag(dir: &str, version: &str) {
    let Some(tag) = git(dir, &["describe", "--exact-match", "--tags", "--match", "v[0-9]*"]) else {
        return;
    };
    let expected = format!("v{version}");
    if tag != expected && git(dir, &["tag", "--list", &expected]).is_some_and(|s| !s.is_empty())
    {
        panic!(
            "HEAD is tagged {tag} but Cargo.toml says version {version}: \
             a release tag and the Cargo version must agree"
        );
    }
}

/// One git command, trimmed, or `None` when git is missing or the command fails.
fn git(dir: &str, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}
