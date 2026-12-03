//! The WebAuthn registration and authentication ceremony, through
//! `webauthn-rs`.
//!
//! This module is the one part of the crate that knows about WebAuthn, the way
//! `jwt` is the one part that knows about JWTs. `m6-auth-server` calls these
//! four operations behind its routes, and holds the challenge state between the
//! begin and finish halves in its own loop. The state types below are the
//! structs the server stores in memory, so the crate's
//! `danger-allow-state-serialisation` feature is not enabled.
//!
//! A passkey is a public key credential. The server stores the `Passkey` the
//! registration finishes with, and the authentication finishes with the
//! credential id and an updated counter, both of which the caller writes back
//! through the `passkeys` table.

use anyhow::{anyhow, Result};

pub use webauthn_rs::prelude::{
    AuthenticationResult, CreationChallengeResponse, CredentialID, Passkey, PasskeyAuthentication,
    PasskeyRegistration, PublicKeyCredential, RegisterPublicKeyCredential,
    RequestChallengeResponse, Url, Uuid, WebauthnError,
};

/// The relying-party settings and the ceremony engine.
///
/// Built once at start from the `[passkey]` config and shared by every request,
/// the way the JWT engine is built from the keys.
#[derive(Debug, Clone)]
pub struct Webauthn {
    inner: webauthn_rs::Webauthn,
}

impl Webauthn {
    /// Build the engine from the relying-party id, the allowed origins and the
    /// name.
    ///
    /// `rp_id` must be an effective domain of the first origin, and the builder
    /// refuses a start that breaks the rule, so a wrong relying-party id is a
    /// start failure, exit 2, rather than a token that never verifies. The
    /// later origins are appended without that check, the way a native
    /// application origin is, so a site that serves one name on several hosts
    /// lists every host and a passkey registered on one works on all of them.
    pub fn new(rp_id: &str, rp_origins: &[String], rp_name: &str) -> Result<Self> {
        let (first, rest) = rp_origins
            .split_first()
            .ok_or_else(|| anyhow!("[passkey] rp_origins must name at least one origin"))?;
        let first_origin =
            Url::parse(first).map_err(|e| anyhow!("[passkey] rp_origins[0] is not a URL: {e}"))?;
        let mut builder = webauthn_rs::WebauthnBuilder::new(rp_id, &first_origin).map_err(|e| {
            anyhow!(
                "[passkey] rp_id {rp_id:?} is not an effective domain of rp_origins[0] {first:?}: {e}"
            )
        })?;
        for extra in rest {
            let origin = Url::parse(extra)
                .map_err(|e| anyhow!("[passkey] rp_origins entry {extra:?} is not a URL: {e}"))?;
            builder = builder.append_allowed_origin(&origin);
        }
        let inner = builder
            .rp_name(rp_name)
            .build()
            .map_err(|e| anyhow!("building the WebAuthn engine: {e}"))?;
        Ok(Webauthn { inner })
    }

    /// The origins a finish accepts, for the wrong-origin test's reference.
    pub fn allowed_origins(&self) -> &[Url] {
        self.inner.get_allowed_origins()
    }

    /// Start a registration. The caller stores the returned
    /// [`PasskeyRegistration`] and sends the [`CreationChallengeResponse`] to
    /// the browser, which passes it to `navigator.credentials.create`.
    ///
    /// `user_id` is the account id, parsed back into a UUID so the WebAuthn
    /// user handle is the account's own stable id.
    pub fn begin_registration(
        &self,
        user_id: &str,
        username: &str,
        display_name: &str,
        exclude: Option<Vec<CredentialID>>,
    ) -> Result<(CreationChallengeResponse, PasskeyRegistration)> {
        let uid = Uuid::parse_str(user_id)
            .map_err(|e| anyhow!("the user id {user_id:?} is not a UUID: {e}"))?;
        self.inner
            .start_passkey_registration(uid, username, display_name, exclude)
            .map_err(|e| anyhow!("starting passkey registration: {e}"))
    }

    /// Finish a registration. The caller passes the browser's
    /// [`RegisterPublicKeyCredential`] and the stored [`PasskeyRegistration`],
    /// and stores the returned [`Passkey`] against the account.
    pub fn finish_registration(
        &self,
        reg: &RegisterPublicKeyCredential,
        state: &PasskeyRegistration,
    ) -> Result<Passkey> {
        self.inner
            .finish_passkey_registration(reg, state)
            .map_err(|e| anyhow!("finishing passkey registration: {e}"))
    }

    /// Start an authentication. The caller passes the account's stored
    /// passkeys, stores the returned [`PasskeyAuthentication`] and sends the
    /// [`RequestChallengeResponse`] to the browser.
    pub fn begin_authentication(
        &self,
        creds: &[Passkey],
    ) -> Result<(RequestChallengeResponse, PasskeyAuthentication)> {
        self.inner
            .start_passkey_authentication(creds)
            .map_err(|e| anyhow!("starting passkey authentication: {e}"))
    }

    /// Finish an authentication. The caller passes the browser's
    /// [`PublicKeyCredential`] and the stored [`PasskeyAuthentication`], and
    /// writes the returned counter and backup state back to the stored passkey.
    pub fn finish_authentication(
        &self,
        reg: &PublicKeyCredential,
        state: &PasskeyAuthentication,
    ) -> Result<AuthenticationResult> {
        self.inner
            .finish_passkey_authentication(reg, state)
            .map_err(|e| anyhow!("finishing passkey authentication: {e}"))
    }
}
