#![no_main]

use libfuzzer_sys::fuzz_target;

// HTTP/1 request parsing: `m6_core::h1::parse_request`.
//
// The entry point every HTTP/1 connection drives, including the chunked body
// decoder and the request-line and head-size limits. A panic or a hang here is
// a denial of service on the edge, so the target just feeds bytes and lets
// libFuzzer watch for either.
fuzz_target!(|data: &[u8]| {
    let _ = m6_core::h1::parse_request(data);
});
