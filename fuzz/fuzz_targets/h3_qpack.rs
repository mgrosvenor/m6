#![no_main]

use libfuzzer_sys::fuzz_target;

// HTTP/3 QPACK decoding, through quiche's QPACK decoder.
//
// m6-http decodes QPACK header blocks through the vendored quiche fork, so the
// decoder itself is quiche's `h3::qpack::Decoder::decode`. The same entry point
// quiche's own `qpack_decode` fuzz target drives.
fuzz_target!(|data: &[u8]| {
    let mut decoder = quiche::h3::qpack::Decoder::new();
    let _ = decoder.decode(data, u64::MAX);
});
