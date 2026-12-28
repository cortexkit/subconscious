use serde::{de::DeserializeOwned, Serialize};
use subc_control::machine::*;
use tokio::time::timeout;

use crate::{ModuleHandle, ScopeCallError, CATALOG_UPDATE_TIMEOUT};

impl ModuleHandle {
    /// The installation's salted system fingerprint from registration. A
    /// reference held across a resume remains valid for the earlier connection.
    pub fn system(&self) -> Option<&str> {
        self.generations.metadata().machine.system.as_deref()
    }

    /// When this installation most recently took the old computer's place.
    pub fn counts_since_ms(&self) -> Option<u64> {
        self.generations.metadata().machine.counts_since_ms
    }

    /// When this computer most recently took back its place after being
    /// replaced. A later decision on a copy does not change this time.
    pub fn counts_again_ms(&self) -> Option<u64> {
        self.generations.metadata().machine.counts_again_ms
    }

    /// The service's current computer decision on the module connection.
    pub async fn machine_status(&self) -> Result<MachineStatusReply, ScopeCallError> {
        self.machine_call(&MachineStatusRequest::new()).await
    }

    /// Confirm receipt by the account. Only the reserved account module may
    /// report it, with the timestamp of the decision the account acknowledged.
    pub async fn machine_account_told(&self, counts_since_ms: u64) -> Result<(), ScopeCallError> {
        self.machine_call::<MachineAccountToldReply>(&MachineAccountToldRequest::new(
            counts_since_ms,
        ))
        .await
        .map(drop)
    }

    /// Report that the account recognizes another copy. The service drains
    /// all modules, including this connection's module after the answer.
    pub async fn machine_replaced(&self, at_ms: u64, same_key: bool) -> Result<(), ScopeCallError> {
        self.machine_call::<MachineReplacedReply>(&MachineReplacedRequest::new(at_ms, same_key))
            .await
            .map(drop)
    }

    pub(crate) async fn machine_call<T: DeserializeOwned>(
        &self,
        request: &impl Serialize,
    ) -> Result<T, ScopeCallError> {
        let shared = self.shared();
        shared
            .check_upgrade_fence()
            .map_err(ScopeCallError::from_control_error)?;
        let body = serde_json::to_vec(request)
            .map_err(|error| ScopeCallError::Protocol(error.to_string()))?;
        let mut reply = Self::control_request(shared, body, None).await?;
        let frame = timeout(CATALOG_UPDATE_TIMEOUT, reply.next())
            .await
            .map_err(|_| ScopeCallError::Timeout)??
            .ok_or(ScopeCallError::ConnectionClosed)?;
        serde_json::from_slice(&frame.body)
            .map_err(|error| ScopeCallError::Protocol(error.to_string()))
    }
}
