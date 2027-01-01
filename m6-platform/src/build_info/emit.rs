// The build-script half of `super::build_info`.
//
// It is included by `m6-platform/build.rs` and by the module itself, so one
// implementation serves both callers. A crate that links m6-platform uses it
// as a build dependency and calls `emit` from its own `build.rs`.
//
// Cargo runs a build script once per crate, and `cargo:rustc-env` names a
// variable for that crate's compilation only. That is why every crate emits its
// own six constants. A binary that links two m6 crates built from different
// commits carries both answers, and `--version-full` shows the difference.

use std::process::{Command, Stdio};

/// Emit this crate's name, version, commit, dirty flag, on-main flag and
/// release flag for its build.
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
    let on_main = on_main(&manifest_dir);
    let release = !dirty && on_main;

    println!("cargo:rustc-env=M6_BUILD_NAME={name}");
    println!("cargo:rustc-env=M6_BUILD_VERSION={version}");
    println!("cargo:rustc-env=M6_BUILD_COMMIT={commit}");
    println!("cargo:rustc-env=M6_BUILD_DIRTY={}", u8::from(dirty));
    println!("cargo:rustc-env=M6_BUILD_ON_MAIN={}", u8::from(on_main));
    println!("cargo:rustc-env=M6_BUILD_RELEASE={}", u8::from(release));

    // The commit and the index are what `rev-parse` and `status` read, so a new
    // commit or a staged change rebuilds the crate that carries the identity.
    // An unstaged change to a file in this package is caught by the directory
    // watch below. A change in another package is that package's own rebuild,
    // and the dirty flag describes the tree at this crate's build.
    //
    // `origin/main` moves when a merge lands, and the answer goes stale unless
    // the build script re-runs. The ref lives as a loose file or packed, so
    // both are watched. The workspace root's Cargo.toml and Cargo.lock name the
    // version a release reports, so a version bump rebuilds the identity.
    if let Some(git_dir) = git(&manifest_dir, &["rev-parse", "--absolute-git-dir"]) {
        println!("cargo:rerun-if-changed={git_dir}/HEAD");
        println!("cargo:rerun-if-changed={git_dir}/index");
        println!("cargo:rerun-if-changed={git_dir}/refs/remotes/origin/main");
        println!("cargo:rerun-if-changed={git_dir}/packed-refs");
    }
    if !manifest_dir.is_empty() {
        println!("cargo:rerun-if-changed={manifest_dir}");
        if let Some(root) = std::path::Path::new(&manifest_dir).parent() {
            for file in ["Cargo.toml", "Cargo.lock"] {
                let path = root.join(file);
                if path.exists() {
                    println!("cargo:rerun-if-changed={}", path.display());
                }
            }
        }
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

/// Whether HEAD is on the first-parent chain of `refs/remotes/origin/main`.
///
/// The owner's version rule names `main`, not a tag: a clean tree whose HEAD
/// is on `main` prints the bare `X.Y.Z`, a dirty tree on `main` prints
/// `X.Y.Z+`, and a tree off main carries its commit hash. `main` is
/// `refs/remotes/origin/main`, the full reference name, and only its
/// first-parent chain counts. A feature commit that a merge brought into main
/// is an ancestor of `origin/main` but sits on a side branch, not on that
/// chain, so it is not a release. A checkout with no `origin/main` is not
/// a release either: a local `main` in a cargo git-dependency checkout points
/// at one pinned commit and must not mark it released. Git missing, no commit
/// or no `origin/main` ref is not a release.
fn on_main(dir: &str) -> bool {
    let Some(head) = git(dir, &["rev-parse", "HEAD"]).filter(|s| !s.is_empty()) else {
        return false;
    };
    git(dir, &["rev-list", "--first-parent", "refs/remotes/origin/main"])
        .is_some_and(|mainline| mainline.lines().any(|line| line == head))
}

/// Whether `dir` holds a release: a clean tree whose HEAD is on the
/// first-parent chain of `origin/main`.
///
/// The build script does not call this: it reads `git_identity` and `on_main`
/// once each and combines them, so the tree is not walked twice. The
/// git-level decision stays available to the module's tests, which exercise it
/// directly.
#[cfg(test)]
fn is_release(dir: &str) -> bool {
    !git_identity(dir).1 && on_main(dir)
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
