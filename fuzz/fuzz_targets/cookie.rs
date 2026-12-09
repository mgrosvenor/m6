#![no_main]

use libfuzzer_sys::fuzz_target;

// Cookie parsing: `m6_core::request::parse_cookies` and the single-cookie
// `cookie` lookup.
fuzz_target!(|data: &[u8]| {
    let s = String::from_utf8_lossy(data);
    let _ = m6_core::request::parse_cookies(&s);
    let _ = m6_core::request::cookie(&s, "session");
});
