#![no_main]

use libfuzzer_sys::fuzz_target;

// Auth-claims parsing: `m6_core::request::parse_auth_claims`.
//
// Decodes the `X-Auth-Claims` header (base64-encoded JSON) into the username,
// sub, groups and roles fields every protected request reads.
fuzz_target!(|data: &[u8]| {
    let s = String::from_utf8_lossy(data);
    let _ = m6_core::request::parse_auth_claims(&s);
});
