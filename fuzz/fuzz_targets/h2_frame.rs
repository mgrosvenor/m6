#![no_main]

use libfuzzer_sys::fuzz_target;

// HTTP/2 frame parsing: `m6_http_lib::http2::parse_frames`.
//
// Feeds raw bytes into the same `process_frame` loop a live connection drives,
// past the preface, so every frame header, length and shape check a remote
// peer reaches is exercised without a socket in the way.
fuzz_target!(|data: &[u8]| {
    let _ = m6_http_lib::http2::parse_frames(data);
});
