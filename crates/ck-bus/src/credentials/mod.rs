//! Credentials: vault roots, per-process keys held in memory, and the user JWTs ck-bus
//! builds and has a root sign.
//!
//! Under the credential design the vault holds only root keys, made by an operator
//! ceremony. ck-bus generates every per-process user key in its own memory, builds the
//! user JWT with the generated grant, and has the right root sign it through
//! `credential.sign`. It reads a root's public half through `credential.public_key` and
//! builds every NATS encoding (nkey string, JWT) itself. The vault is never asked for a
//! secret half.
//!
//! This area's seam is `VaultSigning`: production implements it over a subc route to
//! `claustrum` carrying ck-bus's consumer identity, and acceptance serves the same wire
//! from throwaway keys.

pub mod custody;
pub mod identity;
pub mod issue;
pub mod jwt;
pub mod latest_issue;
pub mod lifetime;
pub mod nkey;
pub mod refusal;
pub mod renewal;
pub mod roots;
pub mod vault;
pub mod wire;

use std::sync::Arc;

use custody::KeyCustody;
use issue::{IssueError, SignedUserJwt, UserJwtRequest};
use latest_issue::LatestIssue;
use lifetime::JwtLifetime;
use roots::KeyIdLedger;
use vault::{ClaustrumRoute, VaultSigning};

/// The credentials area as wired at start: the vault route, the in-memory key custody,
/// and the `key_id` of every root signed with.
pub struct Credentials {
    pub vault: Arc<dyn VaultSigning>,
    pub custody: KeyCustody,
    pub key_ids: KeyIdLedger,
    /// How far back a revocation has to reach to cover every JWT signed here.
    pub latest_issue: LatestIssue,
    /// The `exp` every user JWT this process signs carries, and when it is renewed.
    pub lifetime: JwtLifetime,
    /// The JWT each of ck-bus's own users presents on its next connect, kept current by
    /// the renewal tasks.
    pub own_jwts: renewal::OwnJwts,
    pub federation_account_update: tokio::sync::Mutex<()>,
    /// Signalled when a module's request got the federation key from the vault, so the
    /// hand-off mover, which may be waiting after a refusal, tries again at once.
    pub federation_key_allowed: tokio::sync::Notify,
}

impl Credentials {
    /// R16's production lifetime.
    pub fn new(vault: Arc<dyn VaultSigning>) -> Self {
        Self::with_lifetime(vault, JwtLifetime::default())
    }

    pub fn with_lifetime(vault: Arc<dyn VaultSigning>, lifetime: JwtLifetime) -> Self {
        Self {
            vault,
            custody: KeyCustody::new(),
            key_ids: KeyIdLedger::new(),
            latest_issue: LatestIssue::default(),
            lifetime,
            own_jwts: renewal::OwnJwts::default(),
            federation_account_update: tokio::sync::Mutex::new(()),
            federation_key_allowed: tokio::sync::Notify::new(),
        }
    }

    /// The area for a supervised ck-bus, reaching the vault over its own subc route. No
    /// I/O happens until the first vault call.
    pub fn supervised() -> Result<Self, String> {
        Ok(Self::with_lifetime(
            Arc::new(ClaustrumRoute::supervised()?),
            JwtLifetime::for_process()?,
        ))
    }

    /// Signs a user JWT and remembers its `iat` for later revocations. Everything in
    /// ck-bus that gives out a user JWT signs it through here.
    pub async fn sign_user(
        &self,
        request: &UserJwtRequest<'_>,
    ) -> Result<SignedUserJwt, IssueError> {
        self.latest_issue.note(request.issued_at);
        issue::sign_user_jwt(self.vault.as_ref(), &self.key_ids, request).await
    }
}
