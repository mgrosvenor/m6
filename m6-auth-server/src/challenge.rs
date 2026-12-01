//! The in-memory store of outstanding WebAuthn ceremonies.
//!
//! A begin route stores the ceremony state and returns a challenge id. The
//! finish route takes the state by that id. The store is in memory, owned by
//! the loop in a `RefCell`, the way the rate limiter is, because the loop is
//! one thread and the two halves of one ceremony always reach the same login
//! process.
//!
//! Three rules bound it. A challenge is single-use: `take` removes it whatever
//! the outcome. A challenge expires: an entry older than the `[passkey]
//! challenge_ttl` is refused. A cap from `m6_core::limits::CHALLENGES` stops an
//! abandoned begin from growing the process without end.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use m6_auth::webauthn::{PasskeyAuthentication, PasskeyRegistration};

/// One ceremony's state between begin and finish.
pub enum ChallengeState {
    /// A registration in progress, bound to the account and label chosen at
    /// begin, because the authenticator's reply carries neither.
    Register {
        state: PasskeyRegistration,
        user_id: String,
        name: String,
    },
    /// An authentication in progress, bound to the account named at begin so
    /// the finish knows whose tokens to issue, and the `next` target the begin
    /// carried for the finish to answer.
    Authenticate {
        state: PasskeyAuthentication,
        user_id: String,
        next: String,
    },
}

/// The store the loop owns, with its cap and its time to live.
pub struct ChallengeStore {
    entries: HashMap<String, (Instant, ChallengeState)>,
    max: usize,
    ttl: Duration,
}

impl ChallengeStore {
    pub fn new(max: usize, ttl: Duration) -> Self {
        ChallengeStore {
            entries: HashMap::new(),
            max,
            ttl,
        }
    }

    /// Store a ceremony state and return its challenge id.
    ///
    /// Returns `None` when the store is full of live challenges, so the caller
    /// answers 503 rather than dropping the oldest ceremony or growing without
    /// a bound. Expired entries are removed first, so a full store of dead
    /// challenges still admits a new one.
    pub fn insert(&mut self, state: ChallengeState) -> Option<String> {
        self.sweep();
        if self.entries.len() >= self.max {
            return None;
        }
        let id = m6_core::random::random_hex_token::<32>();
        self.entries
            .insert(id.clone(), (m6_core::platform::now(), state));
        Some(id)
    }

    /// Take a ceremony state by challenge id, consuming it.
    ///
    /// A second call with the same id, and an id whose ceremony expired, both
    /// return `None`, so a replayed challenge cannot reach the finish.
    pub fn take(&mut self, id: &str) -> Option<ChallengeState> {
        let entry = self.entries.remove(id)?;
        if entry.0.elapsed() > self.ttl {
            return None;
        }
        Some(entry.1)
    }

    /// Drop every challenge whose time has passed.
    fn sweep(&mut self) {
        self.entries.retain(|_, (at, _)| at.elapsed() <= self.ttl);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use m6_auth::webauthn::Webauthn;

    fn registration_state() -> ChallengeState {
        let wauthn =
            Webauthn::new("example.com", "https://example.com", "example.com").expect("an engine");
        let (_, state) = wauthn
            .begin_registration(
                "00000000-0000-0000-0000-000000000000",
                "alice",
                "Alice",
                None,
            )
            .expect("a registration state");
        ChallengeState::Register {
            state,
            user_id: "user-1".to_string(),
            name: "phone".to_string(),
        }
    }

    #[test]
    fn a_challenge_is_taken_once() {
        let mut store = ChallengeStore::new(128, Duration::from_secs(300));
        let id = store.insert(registration_state()).expect("an id");
        assert!(store.take(&id).is_some(), "the first take succeeds");
        assert!(store.take(&id).is_none(), "the second take finds nothing");
    }

    #[test]
    fn an_unknown_challenge_is_none() {
        let mut store = ChallengeStore::new(128, Duration::from_secs(300));
        assert!(store.take("absent").is_none());
    }

    #[test]
    fn an_expired_challenge_is_refused() {
        let mut store = ChallengeStore::new(128, Duration::from_secs(0));
        let id = store.insert(registration_state()).expect("an id");
        assert!(store.take(&id).is_none(), "a zero ttl expires at once");
    }

    #[test]
    fn a_full_store_refuses_a_new_challenge_but_admits_after_a_sweep() {
        let mut store = ChallengeStore::new(1, Duration::from_secs(300));
        let first = store.insert(registration_state()).expect("the first id");
        assert!(
            store.insert(registration_state()).is_none(),
            "the cap holds"
        );
        // Taking the first frees a slot.
        assert!(store.take(&first).is_some());
        assert!(store.insert(registration_state()).is_some(), "room again");
    }

    #[test]
    fn an_expired_entry_is_swept_before_insert() {
        let mut store = ChallengeStore::new(1, Duration::ZERO);
        let _ = store.insert(registration_state()).expect("the first id");
        // The entry expired at once, so the store admits the next one.
        assert!(
            store.insert(registration_state()).is_some(),
            "the expired entry was swept"
        );
    }
}
