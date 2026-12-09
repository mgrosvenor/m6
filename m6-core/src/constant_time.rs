//! Constant-time comparison of secret bytes.
//!
//! A secret comparison must not branch on the byte being compared. A plain
//! `==` over secret bytes returns as soon as two bytes differ, so the time it
//! takes reveals how many leading bytes matched, and an attacker who can time
//! the comparison reads the secret one byte at a time. [`eq`] compares two byte
//! slices in time independent of their contents, and [`eq_str`] does the same
//! for strings.
//!
//! Every comparison m6 itself implements over secret bytes goes through one of
//! these two functions. The comparisons m6 delegates to a library that promises
//! constant time (bcrypt for passwords, `jsonwebtoken` for signatures,
//! `webauthn-rs` for passkey challenges) are not re-implemented here.
//!
//! `m6-core/tests/secret_comparisons.rs` audits the workspace source and fails
//! on a plain `==` or `!=` over secret bytes, so a new secret comparison cannot
//! silently fall back to the ordinary operator.

use subtle::ConstantTimeEq;

/// True when `a` and `b` hold the same bytes, in time independent of the bytes.
///
/// The two lengths are known to the caller and are therefore not secret, so a
/// length difference is answered by the length check alone. The byte-by-byte
/// comparison is constant-time through the `subtle` crate.
#[inline]
pub fn eq(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).into()
}

/// [`eq`] for strings.
#[inline]
pub fn eq_str(a: &str, b: &str) -> bool {
    eq(a.as_bytes(), b.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_slices_compare_equal() {
        assert!(eq(b"secret", b"secret"));
        assert!(eq(&[], &[]));
    }

    #[test]
    fn differing_slices_compare_unequal() {
        assert!(!eq(b"secret", b"secret!"));
        assert!(!eq(b"secret", b"secrez"));
        assert!(!eq(b"", b"x"));
    }

    #[test]
    fn equal_strings_compare_equal() {
        assert!(eq_str("a-token", "a-token"));
        assert!(eq_str("", ""));
    }

    #[test]
    fn differing_strings_compare_unequal() {
        assert!(!eq_str("a-token", "a-tokem"));
        assert!(!eq_str("", "x"));
    }
}
