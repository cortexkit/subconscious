use super::{
    control_flags, next_module_control_corr, Arc, ErrorBody, Frame, FrameType, ModuleHandle,
    ModuleHandleShared, CATALOG_UPDATE_TIMEOUT,
};
use serde::{de::DeserializeOwned, Serialize};
use std::fmt;
pub use subc_control::{
    PermissionSetupFeature, PermissionSetupFileIdentity, PermissionSetupInstallId,
    PermissionSetupInvalidParams, PermissionSetupInventoryModule, PermissionSetupInventoryReply,
    PermissionSetupInventoryRequest, PermissionSetupInventoryRow, PermissionSetupModule,
    PermissionSetupPendingRequest, PermissionSetupPermission, PermissionSetupProgram,
    PermissionSetupRequestId, PermissionSetupResolveReply, PermissionSetupResolveRequest,
    PermissionSetupRow, PermissionSetupShowReply, PermissionSetupShowRequest,
    PermissionSetupTarget, PermissionSetupWatchRequest, PermissionSetupWatchSnapshot,
    PermissionSetupWithdrawReply, PermissionSetupWithdrawRequest, PermissionStatusPair,
    PermissionStatusParams, PermissionStatusReply, PermissionStatusRequest, PermissionStatusResult,
    PermissionStatusRow, PermissionStatusState, PERMISSION_SETUP_MACOS_ROWS,
};
use tokio::{
    sync::oneshot,
    time::{timeout_at, Instant},
};

/// A permission setup operation failed. Transport diagnostics and daemon
/// messages and details are intentionally not retained.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PermissionSetupError {
    /// The current connection did not advertise the operation. Nothing was sent.
    Unsupported,
    /// The local arguments are invalid. Nothing was sent.
    InvalidParams,
    /// The setup request was not dispatched.
    NotSent,
    /// The request may have been dispatched, but its outcome was not received.
    OutcomeUnknown,
    /// The peer sent an invalid reply or ended a watch without a terminal error.
    Protocol,
    /// An Error frame returned a machine-readable daemon code.
    Refused { code: String },
}

impl PermissionSetupError {
    /// The daemon's refusal code, unchanged. Local failures have no daemon code.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Refused { code } => Some(code),
            _ => None,
        }
    }

    pub(crate) fn refused(body: ErrorBody) -> Self {
        let code = body.code;
        if (1..=64).contains(&code.len())
            && code
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
        {
            Self::Refused { code }
        } else {
            Self::Protocol
        }
    }
}

impl fmt::Display for PermissionSetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => {
                f.write_str("daemon did not advertise this permission setup operation")
            }
            Self::InvalidParams => f.write_str("invalid permission setup arguments"),
            Self::NotSent => f.write_str("permission setup request was not sent"),
            Self::OutcomeUnknown => f.write_str("permission setup outcome is unknown"),
            Self::Protocol => f.write_str("invalid permission setup reply"),
            Self::Refused { code } => write!(f, "permission setup refused ({code})"),
        }
    }
}

impl std::error::Error for PermissionSetupError {}

struct SetupWaiter<'a> {
    connection: &'a ModuleHandleShared,
    correlation: u64,
}

impl Drop for SetupWaiter<'_> {
    fn drop(&mut self) {
        // Forget only the reply. A show accepted by the daemon stays live.
        self.connection
            .lock_inner()
            .pending_permission_setup
            .remove(&self.correlation);
    }
}

impl ModuleHandle {
    /// Ask the trusted local Desktop to show permission guidance. The daemon
    /// returns the request ID and remaining lifetime in milliseconds. Dropping
    /// the future does not withdraw an accepted request.
    pub async fn setup_show(
        &self,
        feature: PermissionSetupFeature,
        permissions: Vec<PermissionSetupPermission>,
    ) -> Result<(PermissionSetupRequestId, u64), PermissionSetupError> {
        let request = PermissionSetupShowRequest::new(feature, permissions)
            .map_err(|_| PermissionSetupError::InvalidParams)?;
        let reply: PermissionSetupShowReply = self
            .setup_module_call(PermissionSetupShowRequest::OP, request)
            .await?;
        Ok((reply.request_id, reply.remaining_ms))
    }

    /// Withdraw this registration's request, if it is still live.
    pub async fn setup_withdraw(
        &self,
        request_id: PermissionSetupRequestId,
    ) -> Result<(), PermissionSetupError> {
        let _: PermissionSetupWithdrawReply = self
            .setup_module_call(
                PermissionSetupWithdrawRequest::OP,
                PermissionSetupWithdrawRequest::new(request_id),
            )
            .await?;
        Ok(())
    }

    async fn setup_module_call<T: DeserializeOwned>(
        &self,
        op: &'static str,
        request: impl Serialize,
    ) -> Result<T, PermissionSetupError> {
        let deadline = Instant::now() + CATALOG_UPDATE_TIMEOUT;
        let shared = self
            .generations
            .with_current(|current, ack| {
                ack.ops
                    .iter()
                    .any(|advertised| advertised == op)
                    .then(|| Arc::clone(current))
            })
            .ok_or(PermissionSetupError::Unsupported)?;
        #[cfg(test)]
        advertisement_test_hook::run(op);
        let body = serde_json::to_vec(&request).map_err(|_| PermissionSetupError::NotSent)?;
        let (writer, frame, reply) = self.generations.with_current(|current, _| {
            if !Arc::ptr_eq(current, &shared) {
                return Err(PermissionSetupError::NotSent);
            }
            let mut inner = shared.lock_inner();
            if inner.closed || inner.upgrade.fenced() {
                return Err(PermissionSetupError::NotSent);
            }
            let writer = inner.writer.clone().ok_or(PermissionSetupError::NotSent)?;
            let corr = next_module_control_corr(&mut inner).ok_or(PermissionSetupError::NotSent)?;
            let frame = Frame::build_with_version(
                shared.negotiated_ver,
                FrameType::Request,
                control_flags(),
                0,
                0,
                corr,
                body,
            )
            .map_err(|_| PermissionSetupError::NotSent)?;
            let (tx, rx) = oneshot::channel();
            inner.pending_permission_setup.insert(corr, tx);
            Ok((writer, frame, rx))
        })?;
        let _waiter = SetupWaiter {
            connection: &shared,
            correlation: frame.header.corr,
        };
        let permit = timeout_at(deadline, shared.reserve_request(&writer))
            .await
            .map_err(|_| PermissionSetupError::NotSent)?
            .map_err(|_| PermissionSetupError::NotSent)?;
        // A writer may have been full while the connection was replaced. Commit
        // under the same lock as replacement and never try the new writer.
        self.generations.with_current(|current, _| {
            if !Arc::ptr_eq(current, &shared) {
                return Err(PermissionSetupError::NotSent);
            }
            let inner = shared.lock_inner();
            if inner.closed || inner.upgrade.fenced() || Instant::now() >= deadline {
                return Err(PermissionSetupError::NotSent);
            }
            permit.send(frame);
            Ok(())
        })?;
        let reply = timeout_at(deadline, reply)
            .await
            .map_err(|_| PermissionSetupError::OutcomeUnknown)?
            .map_err(|_| PermissionSetupError::OutcomeUnknown)?;
        match reply.header.ty {
            FrameType::Response => decode(&reply.body),
            FrameType::Error => Err(PermissionSetupError::refused(decode(&reply.body)?)),
            _ => Err(PermissionSetupError::Protocol),
        }
    }
}

pub(crate) fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, PermissionSetupError> {
    serde_json::from_slice(body).map_err(|_| PermissionSetupError::Protocol)
}

#[cfg(test)]
pub(crate) mod advertisement_test_hook {
    use std::cell::RefCell;

    type Hook = (&'static str, Box<dyn FnOnce()>);
    thread_local! {
        static AFTER_CHECK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(crate) fn set(op: &'static str, action: impl FnOnce() + 'static) {
        AFTER_CHECK.with(|hook| assert!(hook.replace(Some((op, Box::new(action)))).is_none()));
    }

    pub(crate) fn run(op: &str) {
        let hook = AFTER_CHECK.with(|hook| hook.take());
        if let Some((expected, action)) = hook {
            assert_eq!(expected, op);
            action();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
