//! The public docs never teach a config m6-http refuses.
//!
//! m6-http's system config accepts `[registration]` and rejects `[genid]`,
//! which named the removed generation-ID source. A doc that still shows
//! `[genid]` teaches a table that stops m6-http at start with exit 2. This
//! test scans README.md and every `docs/*.md` for that section header, so the
//! check runs in every build. CHANGELOG.md is history and is not scanned.

use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("m6-http sits in the workspace")
        .to_path_buf()
}

/// Every config section header a doc must not show. `[genid]` is the removed
/// generation-ID table; the check matches the whole `[name]` spelling so it
/// catches both the section and a `[genid] <key>` reference.
fn forbidden_sections() -> Vec<&'static str> {
    vec!["[genid]"]
}

#[test]
fn no_doc_teaches_a_refused_config_section() {
    let root = workspace_root();
    let mut files = vec![root.join("README.md")];
    let mut entries: Vec<PathBuf> = std::fs::read_dir(root.join("docs"))
        .expect("docs directory exists")
        .map(|e| e.expect("entry").path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect();
    entries.sort();
    files.extend(entries);

    let mut failures = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file)
            .unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
        for (i, line) in text.lines().enumerate() {
            for header in forbidden_sections() {
                if line.contains(header) {
                    failures.push(format!("{}:{}: {}", file.display(), i + 1, header));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "docs teach a config m6-http refuses:\n{}",
        failures.join("\n")
    );
}
