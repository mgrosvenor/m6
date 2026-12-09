//! Every secret comparison goes through the one constant-time helper.
//!
//! A plain `==` or `!=` over secret bytes returns at the first differing byte,
//! so its time reveals how many leading bytes matched. m6's own comparisons of
//! secrets (a password, a CSRF token, a flash HMAC digest) must go through
//! [`m6_core::constant_time::eq`] or [`m6_core::constant_time::eq_str`], never
//! the plain operator. This test reads every workspace `src` file from its
//! source and fails on a `==` or `!=` whose operand is a secret-named value.
//!
//! The rule is the value name, not the type: a local named `new_password` holds
//! secret bytes and must not be compared with `==`. A method call such as
//! `event.token()`, whose name ends in `token` but holds a mio token rather
//! than a secret, is not read as a secret here, because the matcher looks at
//! the value's own identifier, not at every word inside it. The identifiers
//! that hold secrets in m6 are the ones the matcher names below.
//!
//! Comparisons delegated to a library that promises constant time (bcrypt,
//! `jsonwebtoken`, `webauthn-rs`) are not in m6's own source as `==` over the
//! secret bytes, and so need no entry here.

use std::path::{Path, PathBuf};

use syn::visit::Visit;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("m6-core sits in the workspace")
        .to_path_buf()
}

/// Every `.rs` file under each workspace member's `src`.
fn sources() -> Vec<PathBuf> {
    let root = workspace_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("the root manifest");
    let manifest: toml::Value = toml::from_str(&manifest).expect("the root manifest parses");
    let members = manifest["workspace"]["members"]
        .as_array()
        .expect("the workspace lists its members");
    let mut out = Vec::new();
    for member in members {
        let src = root
            .join(member.as_str().expect("a member is a path"))
            .join("src");
        collect(&src, &mut out);
    }
    assert!(out.len() > 50, "the walk found only {} files", out.len());
    out
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.expect("a directory entry").path();
        if path.is_dir() {
            collect(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Whether a value's identifier names secret bytes.
///
/// The words a secret value is named by, with the same property and path
/// exclusions as `m6_core::startup::names_a_secret`, plus the challenge and
/// nonce names m6 uses for passkey ceremony state. The CSRF token pair is
/// matched by its two exact names, so the generic word `token` does not catch
/// the many mio `Token` values in the tree.
fn is_secret_identifier(name: &str) -> bool {
    let key = name.to_ascii_lowercase().replace('-', "_");
    if key == "passwordless"
        || key.contains("public_key")
        || key.ends_with("_length")
        || key.ends_with("_page")
        || key.ends_with("_ttl")
        || key.ends_with("_path")
        || key.ends_with("_paths")
        || key.ends_with("_file")
        || key.ends_with("_files")
        || key.ends_with("_dir")
    {
        return false;
    }
    if key == "cookie_token" || key == "field_token" {
        return true;
    }
    if [
        "password",
        "secret",
        "credential",
        "challenge",
        "nonce",
        "private_key",
    ]
    .iter()
    .any(|word| key.contains(word))
        || key.contains("privatekey")
    {
        return true;
    }
    // A keyed hash or message authentication code, matched at word boundaries
    // so `machine` and `signal` are not read as secrets.
    ["mac", "hmac"]
        .iter()
        .any(|word| key.split('_').any(|part| part == *word))
}

/// The secret-named identifier an operand holds, if it is a bare local or a
/// named field access. A method call is not read, so `event.token()` does not
/// count as a `token` value.
fn secret_operand(expr: &syn::Expr) -> Option<String> {
    let name = match expr {
        // A bare local such as `new_password`. A multi-segment path such as
        // `ConfigRole::Secrets` is a variant or constant, not a value, so it
        // is not read here.
        syn::Expr::Path(path) if path.qself.is_none() && path.path.segments.len() == 1 => {
            path.path.segments.last().map(|s| s.ident.to_string())
        }
        syn::Expr::Field(field) => match &field.member {
            syn::Member::Named(ident) => Some(ident.to_string()),
            syn::Member::Unnamed(_) => None,
        },
        _ => None,
    }?;
    is_secret_identifier(&name).then_some(name)
}

/// The secret comparisons in `text`, as the secret identifier names found.
fn secret_comparisons(text: &str) -> Vec<String> {
    let parsed = syn::parse_file(text).unwrap_or_else(|e| panic!("source does not parse: {e}"));
    #[derive(Default)]
    struct Walk(Vec<String>);
    impl<'ast> Visit<'ast> for Walk {
        fn visit_expr_binary(&mut self, expr: &'ast syn::ExprBinary) {
            if matches!(expr.op, syn::BinOp::Eq(_) | syn::BinOp::Ne(_)) {
                for operand in [&expr.left, &expr.right] {
                    if let Some(name) = secret_operand(operand) {
                        self.0.push(name);
                    }
                }
            }
            syn::visit::visit_expr_binary(self, expr);
        }
    }
    let mut walk = Walk::default();
    walk.visit_file(&parsed);
    walk.0
}

#[test]
fn every_secret_comparison_goes_through_the_constant_time_helper() {
    let root = workspace_root();
    let mut found = Vec::new();
    for file in sources() {
        let text = std::fs::read_to_string(&file).expect("a source file is readable");
        for name in secret_comparisons(&text) {
            found.push(format!(
                "{}: {name} compared with == or !=",
                file.strip_prefix(&root).unwrap_or(&file).display()
            ));
        }
    }
    assert!(
        found.is_empty(),
        "these secret values are compared with the plain operator; route them \
through m6_core::constant_time::eq or eq_str:\n{}",
        found.join("\n")
    );
}

/// The matcher flags a plain `==` over a password, a CSRF token and a MAC,
/// and passes the exempt property and path names, so the audit above cannot
/// pass by finding nothing.
#[test]
fn the_matcher_flags_a_plain_secret_comparison_and_passes_the_exemptions() {
    let text = r#"
        fn f() {
            if current_password == new_password { }
            if new_password != new_password_confirm { }
            if cookie_token == field_token { }
            if expected_mac == provided_mac { }
            if passwordless == other { }
            if min_password_length == other { }
            if password_file == other { }
            if machine == other { }
        }
    "#;
    let names = secret_comparisons(text);
    assert!(
        names.iter().any(|n| n == "current_password"),
        "a plain password comparison was not flagged: {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "new_password_confirm"),
        "a plain password-confirm comparison was not flagged: {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "cookie_token") && names.iter().any(|n| n == "field_token"),
        "a plain CSRF token comparison was not flagged: {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "expected_mac") && names.iter().any(|n| n == "provided_mac"),
        "a plain MAC comparison was not flagged: {names:?}"
    );
    for exempt in [
        "passwordless",
        "min_password_length",
        "password_file",
        "machine",
    ] {
        assert!(
            !names.iter().any(|n| n == exempt),
            "{exempt} is a property, path or unrelated word, not secret bytes, and was flagged: {names:?}"
        );
    }
}

/// A method call named `token` is a mio token, not secret bytes, and the
/// matcher does not flag a comparison of two of them.
#[test]
fn the_matcher_does_not_flag_a_mio_token() {
    let text = r#"
        fn f() {
            if event.token() == token { }
        }
    "#;
    assert!(
        secret_comparisons(text).is_empty(),
        "a mio token was read as secret bytes"
    );
}
