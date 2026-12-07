#![no_main]

use libfuzzer_sys::fuzz_target;

// HTTP/2 HPACK header-block parsing: `m6_http_lib::http2::hpack_roundtrip`.
//
// Runs the production sequence, validate then decode, on one block. The `hpack`
// crate carries a known panic on malformed input (RUSTSEC-2023-0084); this
// target proves the validator keeps every hostile block away from that panic.
fuzz_target!(|data: &[u8]| {
    let _ = m6_http_lib::http2::hpack_roundtrip(data);
});
