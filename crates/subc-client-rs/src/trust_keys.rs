//! The request for the daemon's signed list of CortexKit signing keys.

use std::{fmt, sync::Arc, time::Duration};

pub use subc_protocol::session::{
    TrustKeysRefresh, TrustKeysReply, TrustKeysResult, TrustKeysSource,
};
use subc_protocol::{
    session::{TrustKeysGet, TRUST_KEYS_GET_OP},
    ErrorBody, Frame, FrameType,
};
use tokio::{sync::oneshot, time::timeout};

use crate::{CatalogUpdateError, ModuleHandle, ModuleHandleShared, CATALOG_UPDATE_TIMEOUT};

/// The daemon gives a refresh 30 seconds of network time. The rest covers its
/// store locks and, on Windows, starting the download helper.
pub(crate) const REFRESH_TIMEOUT: Duration = Duration::from_secs(45);

/// Why [`ModuleHandle::trust_keys_get`] or
/// [`SubcConsumer::trust_keys_get`](crate::SubcConsumer::trust_keys_get)
/// returned no reply. The connection stays open unless the error is
/// [`Self::ConnectionClosed`].
#[derive(Debug)]
#[non_exhaustive]
pub enum TrustKeysError {
    /// This connection's daemon does not serve the operation. A module learns
    /// that from the daemon's advertisement and sends nothing. A consumer sends
    /// the request, and the daemon answers that it doesn't know it.
    Unsupported,
    /// The daemon's own error, with its code, message and detail. An announced
    /// service upgrade refuses the call here with `module_reloading` and
    /// `detail.reason` `daemon_upgrade`, before anything is sent.
    Refused(Box<ErrorBody>),
    /// The connection closed before the reply arrived, or a consumer could not
    /// connect.
    ConnectionClosed,
    /// No reply arrived in time.
    Timeout,
    /// The reply was malformed or did not answer the request that was sent.
    Protocol(String),
}

impl TrustKeysError {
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

    pub(crate) fn malformed(error: impl fmt::Display) -> Self {
        Self::Protocol(error.to_string())
    }
}

impl fmt::Display for TrustKeysError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("daemon does not serve the signing key list"),
            Self::Refused(body) => {
                write!(
                    f,
                    "signing key list refused: {} ({})",
                    body.message, body.code
                )
            }
            Self::ConnectionClosed => {
                f.write_str("connection closed before the signing key list arrived")
            }
            Self::Timeout => f.write_str("signing key list request timed out"),
            Self::Protocol(message) => write!(f, "invalid signing key list reply: {message}"),
        }
    }
}

impl std::error::Error for TrustKeysError {}

struct Waiter<'a>(&'a ModuleHandleShared, u64);

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        self.0.lock_inner().pending_trust_keys.remove(&self.1);
    }
}

pub(crate) async fn get(
    handle: &ModuleHandle,
    refresh: bool,
) -> Result<TrustKeysReply, TrustKeysError> {
    // Read the connection and its advertisement together, so a reconnect cannot
    // pair one daemon's advertisement with another daemon's connection.
    let (shared, advertised) = handle.generations.with_current(|current, ack| {
        let advertised = ack.ops.iter().any(|op| op == TRUST_KEYS_GET_OP);
        (Arc::clone(current), advertised)
    });
    shared
        .check_upgrade_fence()
        .map_err(TrustKeysError::not_sent)?;
    if !advertised {
        return Err(TrustKeysError::Unsupported);
    }
    let body =
        serde_json::to_vec(&TrustKeysGet::new(refresh)).map_err(TrustKeysError::malformed)?;
    let (corr, writer, rx) = {
        let mut inner = shared.lock_inner();
        if inner.closed {
            return Err(TrustKeysError::ConnectionClosed);
        }
        let writer = inner
            .writer
            .clone()
            .ok_or(TrustKeysError::ConnectionClosed)?;
        let corr =
            crate::next_module_control_corr(&mut inner).ok_or(TrustKeysError::ConnectionClosed)?;
        let (tx, rx) = oneshot::channel();
        inner.pending_trust_keys.insert(corr, tx);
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
    .map_err(TrustKeysError::malformed)?;
    let limit = if refresh {
        REFRESH_TIMEOUT
    } else {
        CATALOG_UPDATE_TIMEOUT
    };
    let reply = timeout(limit, async {
        shared
            .queue_request(&writer, frame)
            .await
            .map_err(TrustKeysError::not_sent)?;
        rx.await.map_err(|_| TrustKeysError::ConnectionClosed)
    })
    .await
    .map_err(|_| TrustKeysError::Timeout)??;
    match reply.header.ty {
        FrameType::Response => read_reply(&reply.body, refresh),
        FrameType::Error => {
            let body = serde_json::from_slice(&reply.body).map_err(TrustKeysError::malformed)?;
            Err(TrustKeysError::Refused(Box::new(body)))
        }
        other => Err(TrustKeysError::Protocol(format!(
            "unexpected terminal frame: {other:?}"
        ))),
    }
}

pub(crate) fn read_reply(body: &[u8], refresh: bool) -> Result<TrustKeysReply, TrustKeysError> {
    let reply: TrustKeysReply = serde_json::from_slice(body).map_err(TrustKeysError::malformed)?;
    // A stored list must never pass for a refreshed one: the caller decides
    // about new installs from the refresh outcome.
    if refresh != matches!(reply.result, TrustKeysResult::Refreshed { .. }) {
        return Err(TrustKeysError::Protocol(format!(
            "reply {:?} does not answer refresh={refresh}",
            reply.result
        )));
    }
    Ok(reply)
}

#[cfg(test)]
mod tests;
