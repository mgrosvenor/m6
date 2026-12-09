#![no_main]

use libfuzzer_sys::fuzz_target;

// Multipart form-data parsing: `m6_core::multipart::parse_upload`.
//
// The contact-form upload path. The input is the whole multipart body, and the
// Content-Type header and field name are fixed, because the boundary they name
// is a property of the caller, not of the bytes under test. The seed corpus
// holds one body that parses, and the target then mutates every byte of the
// boundary scan and the part read.
fuzz_target!(|data: &[u8]| {
    let _ = m6_core::multipart::parse_upload(
        data,
        "multipart/form-data; boundary=seed",
        "upload",
    );
});
