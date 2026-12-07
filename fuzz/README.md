# Fuzzing

libFuzzer targets for the workspace's parsing entry points that a remote peer
or an on-disk file reaches. One target per entry point, each committed with a
seed corpus under `corpus/<target>/`.

Table 1 lists the targets and the entry point each one drives. The entry point
is the function a remote peer or an on-disk file reaches, so a panic or a hang
found by a target is a defect on that boundary.

| target | crate | entry point | what parses |
|---|---|---|---|
| `h1_request` | m6-core | `h1::parse_request` | HTTP/1 request line, headers, chunked body |
| `h2_frame` | m6-http | `http2::parse_frames` | HTTP/2 frame header, length and shape checks |
| `h2_hpack` | m6-http | `http2::hpack_roundtrip` | HTTP/2 HPACK header blocks (validate, then decode) |
| `h3_frame` | quiche | `h3::frame::Frame::from_bytes` | HTTP/3 frame payloads |
| `h3_qpack` | quiche | `h3::qpack::Decoder::decode` | HTTP/3 QPACK header blocks |
| `path_query` | m6-core | `request::{parse_query_string, parse_form_body, url_decode}`, `path::validate_path_param` | query strings, form bodies, path parameters |
| `redirect_rules` | m6-redirect | `rules::Rules::parse` | the redirect list JSON |
| `auth_claims` | m6-core | `request::parse_auth_claims` | the `X-Auth-Claims` header |
| `jwt_decode` | m6-auth | `jwt::JwtEngine::{decode_access, decode_session}` | auth token headers and claims |
| `cookie` | m6-core | `request::{parse_cookies, cookie}` | the `Cookie` header |
| `config_toml` | m6-core | `config::parse_site_toml` | the `site.toml` config format |
| `markdown` | comrak | `markdown_to_html` | Markdown, with m6-md's options |
| `template` | tera | `Tera::add_raw_template` then `render` | templates, with m6-core's autoescaping |
| `multipart` | m6-core | `multipart::parse_upload` | the multipart/form-data upload body |

*Table 1: the fuzz targets and the entry point each drives.*

HTTP/3 frames and QPACK are parsed by the vendored quiche fork, so those two
targets drive quiche's own parsers directly. quiche's `fuzzing` feature is on,
the same flag quiche's own fuzz targets build with.

## Run a target

```sh
cargo +nightly fuzz run h1_request        # run until stopped
cargo +nightly fuzz run h1_request -- -max_total_time=60   # a one-minute run
```

`cargo fuzz` needs a nightly toolchain with `rust-src`. The targets are their
own workspace, not a member of the root one, so the root `cargo build
--workspace` never compiles them.

## When a target finds a crash

The reproducer lands in `artifacts/<target>/`. Convert it to a regression test
in the owning crate first, then fix the defect, then run the target again to
confirm the fix. A crash fixed without a regression test is not fixed.

## CI

`.github/workflows/fuzz.yml` runs every target for 60 seconds on each pull
request, and a scheduled job runs every target for 600 seconds (10 minutes).
