#![no_main]

use libfuzzer_sys::fuzz_target;

// The site.toml config format: `m6_core::config::parse_site_toml`.
//
// Runs the same TOML parse, limits parse and `parse_config` validation as
// `load_traced`, skipping only the file read and the optional secrets merge,
// so a body that parses here parses in a service that loads it from disk.
fuzz_target!(|data: &[u8]| {
    let s = String::from_utf8_lossy(data);
    let _ = m6_core::config::parse_site_toml(&s, std::path::Path::new("."));
});
