#![no_main]

use libfuzzer_sys::fuzz_target;

// Redirect list parsing: `m6_redirect::rules::Rules::parse`.
//
// The Cloudflare Bulk Redirects list-items JSON shape, deserialised and
// indexed into a host-plus-path table. A panic here is a remote denial of
// service on the `POST /m6-redirect/rules` replace path.
fuzz_target!(|data: &[u8]| {
    let _ = m6_redirect::rules::Rules::parse(data);
});
