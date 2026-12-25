//! What the leaf area reaches outside itself, each behind a trait so the unit tests can
//! stand in for callosum, the hub, the local server and the outbox.

use std::time::Duration;

use async_trait::async_trait;
use subc_control::HubUnreachableReason;
use tokio::sync::mpsc;

use crate::{
    bootstrap::plane::LeafLink,
    credentials::refusal::KeyFailure,
    issuance::{HubChange, HubCredentials},
};

/// Why callosum opened no bridge. Whatever isn't known to be about this computer's own
/// account counts as a hub computer that is away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeRefusal {
    pub reason: HubUnreachableReason,
    /// For the log.
    pub message: String,
}

impl From<String> for BridgeRefusal {
    fn from(message: String) -> Self {
        Self {
            reason: HubUnreachableReason::PeerAway,
            message,
        }
    }
}

/// Callosum's hub row and its relay bridge.
#[async_trait]
pub trait Callosum: Send + Sync {
    /// Opens `callosum.hub_watch`. Each notice body arrives on the receiver; the
    /// receiver closing means the watch ended.
    async fn hub_watch(&self) -> Result<mpsc::Receiver<Vec<u8>>, String>;
    /// One `callosum.hub_read` body.
    async fn hub_read(&self) -> Result<Vec<u8>, String>;
    /// `callosum.leaf_bridge_open {fingerprint}`: a loopback port that carries the leaf
    /// link through callosum's session with the hub computer.
    async fn leaf_bridge_open(&self, fingerprint: &str) -> Result<u16, BridgeRefusal>;
}

/// The hub computer's ck-bus, reached through callosum's re-export of its shared ops.
#[async_trait]
pub trait PeerIssuer: Send + Sync {
    /// `ckbus.hub_leaf_issue {leaf_nkey}` on module `fed:<hub fingerprint>:ckbus`: the
    /// leaf user JWT for `leaf_nkey`.
    async fn hub_leaf_issue(
        &self,
        hub_fingerprint: &str,
        leaf_nkey: &str,
    ) -> Result<String, String>;
    /// `leaf_grant_digest` from `ckbus.hub_status` on the same module: the digest of the
    /// grant the hub would issue this computer now, or `None` from a hub whose ck-bus
    /// does not report it.
    async fn hub_leaf_grant_digest(&self, hub_fingerprint: &str) -> Result<Option<String>, String>;
}

/// Where a self hub listens and what it presents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalHubIdentity {
    /// SHA-256 of the hub certificate's SubjectPublicKeyInfo, 64 lowercase hex.
    pub spki_sha256: String,
    pub leaf_port: u16,
}

/// The hub this machine runs, when it is the hub. Its side of ck-bus implements this.
#[async_trait]
pub trait LocalHub: Send + Sync {
    async fn identity(&self) -> Result<LocalHubIdentity, String>;
    /// The port in `identity`, or `None` while it isn't known. The leaf asks on every pass:
    /// the hub moves to another port when another program takes the one it had.
    fn leaf_port(&self) -> Option<u16>;
    /// Issues this machine's own leaf user JWT, as `hub_leaf_issue` does for a peer.
    async fn issue(&self, leaf_nkey: &str) -> Result<String, KeyFailure>;
    /// The digest of the grant `issue` would give now, or `None` while it isn't known.
    fn leaf_grant_digest(&self) -> Option<String>;
}

/// A local hub that never answers, for the tests that run a leaf area without the hub
/// side.
pub struct NoLocalHub;

const NO_LOCAL_HUB: &str = "this ck-bus runs no hub";

#[async_trait]
impl LocalHub for NoLocalHub {
    async fn identity(&self) -> Result<LocalHubIdentity, String> {
        Err(NO_LOCAL_HUB.to_string())
    }

    async fn issue(&self, _leaf_nkey: &str) -> Result<String, KeyFailure> {
        Err(NO_LOCAL_HUB.into())
    }

    fn leaf_port(&self) -> Option<u16> {
        None
    }

    fn leaf_grant_digest(&self) -> Option<String> {
        None
    }
}

/// No modules hold hub credentials, for the tests that run a leaf area without issuance.
pub struct NoHubCredentials;

#[async_trait]
impl HubCredentials for NoHubCredentials {
    fn end(&self, _new_hub: Option<&str>) {}

    async fn close(&self, _change: HubChange) {}
}

/// The local server's view of the leaf connection, through the system account.
#[async_trait]
pub trait LeafLinks: Send + Sync {
    /// The leaf connections bound to the federation account `account`.
    async fn leafs(&self, account: &str) -> Result<Vec<LeafLink>, String>;
    /// Disconnects one leaf connection, so the engine reconnects with a fresh signature.
    async fn kick(&self, link: &LeafLink) -> Result<(), String>;
}

/// Whether ck-bus has an outbound frame in flight on the leaf. A renewal kick waits for
/// a quiet moment so it does not cut a delivery mid-flight.
pub trait OutboundQuiet: Send + Sync {
    /// True when no outbound frame has been in flight for at least `window`.
    fn quiet_for(&self, window: Duration) -> bool;
}

/// Nothing sends on the leaf yet, so it is always quiet.
pub struct AlwaysQuiet;

impl OutboundQuiet for AlwaysQuiet {
    fn quiet_for(&self, _window: Duration) -> bool {
        true
    }
}

/// The federation account on the local server.
#[async_trait]
pub trait FederationAccounts: Send + Sync {
    /// Finds or creates the account and returns its public key.
    async fn ensure(&self) -> Result<String, KeyFailure>;
}
