#![no_main]

use libfuzzer_sys::fuzz_target;

// Path and query normalisation: query-string parsing, percent-decoding,
// form-body parsing and path-parameter validation.
//
// All four run on the same input, interpreted as UTF-8 with lossy decoding,
// which is how the request layer treats bytes that are not a header.
fuzz_target!(|data: &[u8]| {
    let s = String::from_utf8_lossy(data);
    let _ = m6_core::request::parse_query_string(&s);
    let _ = m6_core::request::parse_form_body(data);
    let _ = m6_core::request::url_decode(&s);
    let _ = m6_core::path::validate_path_param(&s, true);
    let _ = m6_core::path::validate_path_param(&s, false);
});
