//! A repo-wide gate: nothing names a real deployment.
//!
//! m6 is public and generic. Docs, examples, tests and fixtures speak in
//! generic edge names, so a real deployment's node names and the time-zone
//! cities it uses never leak into the repository. This test scans every
//! tracked file and fails on the spellings below, the same way a review would
//! but as a test that runs every build.
//!
//! The forbidden spellings are built from single letters here, never written
//! out, so this file is not its own first failure.

use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("m6-http sits in the workspace")
        .to_path_buf()
}

/// A name built from single letters, so the source never spells it.
fn spelled(letters: &[char]) -> String {
    letters.iter().collect()
}

/// Every forbidden spelling and whether it must stand alone as a whole word.
/// The short node names need the whole-word rule so ordinary English words
/// that merely hold the same letters stay out of scope. The city names are
/// matched as substrings, since they are specific enough on their own.
fn forbidden_spellings() -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for short in [
        spelled(&['l', 'o', 'n']),
        spelled(&['c', 'h', 'i']),
        spelled(&['s', 'y', 'd']),
    ] {
        out.push((short, true));
    }
    for city in [
        spelled(&['s', 'y', 'd', 'n', 'e', 'y']),
        spelled(&['l', 'o', 'n', 'd', 'o', 'n']),
        spelled(&['c', 'h', 'i', 'c', 'a', 'g', 'o']),
    ] {
        out.push((city, false));
    }
    out
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether `text` holds `needle`, as a whole word when `whole_word` is set.
fn hit(text: &str, needle: &str, whole_word: bool) -> bool {
    if !whole_word {
        return text.contains(needle);
    }
    let text: Vec<char> = text.chars().collect();
    let needle: Vec<char> = needle.chars().collect();
    if needle.is_empty() || text.len() < needle.len() {
        return false;
    }
    let last = text.len() - needle.len();
    'candidate: for start in 0..=last {
        for (i, nc) in needle.iter().enumerate() {
            if text[start + i] != *nc {
                continue 'candidate;
            }
        }
        let before = start == 0 || !is_word_char(text[start - 1]);
        let after = start + needle.len() == text.len() || !is_word_char(text[start + needle.len()]);
        if before && after {
            return true;
        }
    }
    false
}

fn tracked_files() -> Vec<PathBuf> {
    let root = workspace_root();
    let out = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(&root)
        .output()
        .expect("run git ls-files");
    assert!(
        out.status.success(),
        "git ls-files failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| root.join(String::from_utf8_lossy(p).into_owned()))
        .collect()
}

/// No tracked file names a real deployment's node names or time-zone cities.
#[test]
fn no_tracked_file_names_a_real_deployment() {
    let forbidden = forbidden_spellings();
    for path in tracked_files() {
        let rel = path
            .strip_prefix(workspace_root())
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        if rel.ends_with(".lock") || rel.ends_with(".min.js") {
            continue;
        }
        let bytes = std::fs::read(&path).expect("read a tracked file");
        let text = String::from_utf8_lossy(&bytes).to_lowercase();
        for (needle, whole) in &forbidden {
            if hit(&text, &needle.to_lowercase(), *whole) {
                panic!("{rel} names a real deployment ({needle:?})");
            }
        }
    }
}
