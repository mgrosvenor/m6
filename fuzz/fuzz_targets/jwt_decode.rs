#![no_main]

use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

// A throwaway P-256 key pair so the decoder has a real key to verify against.
// The pair is only a test fixture: it signs nothing and no deployment uses it.
const PRIVATE_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg2imC1WPLPfe1+TkJ
mSmW+McKLE6/4URBVF7rURVyvm6hRANCAATyggpbM2KHEYzFLhzd2OXRA2Yb7SLu
dFkyfNp2RWi9RhCmT4RdAfr5BCIYkPPVYNg50gOicjfyykY+vq4foezN
-----END PRIVATE KEY-----";

const PUBLIC_PEM: &str = "\
-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE8oIKWzNihxGMxS4c3djl0QNmG+0i
7nRZMnzadkVovUYQpk+EXQH6+QQiGJDz1WDYOdIDonI38spGPr6uH6HszQ==
-----END PUBLIC KEY-----";

fn engine() -> &'static m6_auth::jwt::JwtEngine {
    static ENGINE: OnceLock<m6_auth::jwt::JwtEngine> = OnceLock::new();
    ENGINE.get_or_init(|| {
        m6_auth::jwt::JwtEngine::new(
            PRIVATE_PEM,
            PUBLIC_PEM,
            "issuer.example.com".to_string(),
            "audience.example.com".to_string(),
        )
        .expect("the test key pair must build an engine")
    })
}

// Auth token decoding: `m6_auth::jwt::JwtEngine::decode_access` and
// `decode_session`, which verify the signature, algorithm, issuer, audience,
// expiry and `typ` before any claim is read.
fuzz_target!(|data: &[u8]| {
    let token = String::from_utf8_lossy(data);
    let _ = engine().decode_access(&token);
    let _ = engine().decode_session(&token);
});
