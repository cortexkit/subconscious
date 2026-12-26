//! The request with which a module asks the daemon to restart it.

use std::{fmt, sync::Arc};

pub use subc_protocol::session::{
    RESTART_SELF_DECLARATION_CHANGED, RESTART_SELF_OS_PERMISSION_GRANTED,
};
use subc_protocol::{
    session::{ModuleRestartSelf, ModuleRestartSelfReply, MODULE_RESTART_SELF_OP},
    ErrorBody, Frame, FrameType,
};
use tokio::{sync::oneshot, time::timeout};

use crate::{CatalogUpdateError, ModuleHandle, ModuleHandleShared, CATALOG_UPDATE_TIMEOUT};

/// Why [`ModuleHandle::restart_self`] got no answer. The module goes on, and
/// its connection stays open unless the error is [`Self::ConnectionClosed`].
#[derive(Debug)]
#[non_exhaustive]
pub enum RestartSelfError {
    /// The daemon's own error, with its code, message and detail. The code
    /// `restart_self_refused` means that this process is a swap candidate or on
    /// its way out, and `not_supervised` that the daemon didn't start it. An
    /// announced service upgrade refuses the call here with `module_reloading`,
    /// before anything is sent.
    Refused(Box<ErrorBody>),
    /// The connection closed before the answer arrived.
    ConnectionClosed,
    /// No answer arrived in time. The daemon may have taken the request.
    Timeout,
    /// The answer was malformed.
    Protocol(String),
}

impl RestartSelfError {
    /// The refusal code, unchanged. Other failures have none.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Refused(body) => Some(&body.code),
            _ => None,
        }
    }

    fn not_sent(error: CatalogUpdateError) -> Self {
        match error {
            CatalogUpdateError::Rejected(body) => Self::Refused(Box::new(body)),
            _ => Self::ConnectionClosed,
        }
    }

    fn malformed(error: impl fmt::Display) -> Self {
        Self::Protocol(error.to_string())
    }
}

impl fmt::Display for RestartSelfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(body) => {
                write!(f, "restart refused: {} ({})", body.message, body.code)
            }
            Self::ConnectionClosed => f.write_str("connection closed before the restart answer"),
            Self::Timeout => f.write_str("restart request timed out"),
            Self::Protocol(message) => write!(f, "invalid restart answer: {message}"),
        }
    }
}

impl std::error::Error for RestartSelfError {}

struct Waiter<'a>(&'a ModuleHandleShared, u64);

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        self.0.lock_inner().pending_restart_self.remove(&self.1);
    }
}

pub(crate) async fn ask(handle: &ModuleHandle, reason: &str) -> Result<bool, RestartSelfError> {
    // Read the connection and its advertisement together, so a reconnect cannot
    // pair one daemon's advertisement with another daemon's connection.
    let (shared, advertised) = handle.generations.with_current(|current, ack| {
        let advertised = ack.ops.iter().any(|op| op == MODULE_RESTART_SELF_OP);
        (Arc::clone(current), advertised)
    });
    shared
        .check_upgrade_fence()
        .map_err(RestartSelfError::not_sent)?;
    if !advertised {
        return Ok(false);
    }
    let body =
        serde_json::to_vec(&ModuleRestartSelf::new(reason)).map_err(RestartSelfError::malformed)?;
    let (corr, writer, rx) = {
        let mut inner = shared.lock_inner();
        if inner.closed {
            return Err(RestartSelfError::ConnectionClosed);
        }
        let writer = inner
            .writer
            .clone()
            .ok_or(RestartSelfError::ConnectionClosed)?;
        let corr = crate::next_module_control_corr(&mut inner)
            .ok_or(RestartSelfError::ConnectionClosed)?;
        let (tx, rx) = oneshot::channel();
        inner.pending_restart_self.insert(corr, tx);
        (corr, writer, rx)
    };
    let _waiter = Waiter(&shared, corr);
    let frame = Frame::build_with_version(
        shared.negotiated_ver,
        FrameType::Request,
        crate::control_flags(),
        0,
        0,
        corr,
        body,
    )
    .map_err(RestartSelfError::malformed)?;
    let reply = timeout(CATALOG_UPDATE_TIMEOUT, async {
        shared
            .queue_request(&writer, frame)
            .await
            .map_err(RestartSelfError::not_sent)?;
        rx.await.map_err(|_| RestartSelfError::ConnectionClosed)
    })
    .await
    .map_err(|_| RestartSelfError::Timeout)??;
    match reply.header.ty {
        FrameType::Response => serde_json::from_slice::<ModuleRestartSelfReply>(&reply.body)
            .map(|_| true)
            .map_err(RestartSelfError::malformed),
        FrameType::Error => {
            let body: ErrorBody =
                serde_json::from_slice(&reply.body).map_err(RestartSelfError::malformed)?;
            Err(RestartSelfError::Refused(Box::new(body)))
        }
        other => Err(RestartSelfError::Protocol(format!(
            "unexpected terminal frame: {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests;
